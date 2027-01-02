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

//! WebSocket message handler for the Polymarket CLOB API.

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ahash::AHashMap;
use futures_util::future::BoxFuture;
use nautilus_core::string::secret::SecretString;
use nautilus_live::book::snapshot::SnapshotGate;
use nautilus_network::{
    RECONNECTED,
    error::SendError,
    websocket::{AuthTracker, SubscriptionState, WebSocketClient},
};
use serde_json::value::RawValue;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender}; // tokio-import-ok
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;
use zeroize::Zeroize;

use super::{
    client::{POLYMARKET_HEARTBEAT_PAYLOAD, POLYMARKET_HEARTBEAT_SECS, WsChannel},
    messages::{
        MarketInitialSubscribeRequest, MarketSubscribeRequest, MarketUnsubscribeRequest,
        MarketWsMessage, PolymarketQuote, PolymarketQuotes, PolymarketWsAuth, PolymarketWsMessage,
        UserSubscribeRequest, UserWsMessage,
    },
};
use crate::{common::credential::Credential, http::error::sanitize_error_text};

const INITIAL_DUMP: bool = true;
const BOOK_PREFIX_MESSAGES_MAX: usize = 64;
const BOOK_PREFIX_ENTRIES_MAX: usize = 65_536;

/// Commands sent from the outer client to the inner message handler.
#[derive(Debug)]
pub enum HandlerCommand {
    /// Set the `WebSocketClient` for the handler to use.
    SetClient(WebSocketClient),
    /// Disconnect the WebSocket connection.
    Disconnect,
    /// Add asset IDs to the market-channel subscription set and send a subscribe message.
    SubscribeMarket(Vec<String>),
    /// Remove asset IDs from the subscription set and send an unsubscribe message.
    UnsubscribeMarket(Vec<String>),
    /// Cycle asset IDs (unsubscribe then subscribe) without changing desired
    /// subscription state, forcing the venue to emit fresh snapshots.
    CycleMarketSubscription {
        asset_ids: Vec<String>,
        cancel: CancellationToken,
        responder: tokio::sync::oneshot::Sender<CycleMarketOutcome>,
        gate: SnapshotGate,
    },
    /// Send the authenticated subscribe message on the user channel.
    SubscribeUser,
}

/// Outcome of a recovery subscription cycle.
#[derive(Clone, Debug)]
pub enum CycleMarketOutcome {
    /// Both legs wrote on one connection; a fresh snapshot should follow.
    Completed,
    /// Early book messages arrived before the subscribe write finished,
    /// but the bounded prefix overflowed or was invalidated; retry recovery.
    SnapshotLost,
    /// The connection changed mid-cycle; reconnect replay owns restoration.
    ConnectionChanged,
    /// The attempt was abandoned; a written unsubscribe leg was restored.
    Cancelled,
    /// A genuine unsubscribe won before completion; any remaining desired assets
    /// after a written unsubscribe leg were restored.
    NotDesired,
    /// A wire write failed; a written unsubscribe leg was restored.
    SendFailed(SendError),
}

pub(super) struct FeedHandler {
    signal: Arc<AtomicBool>,
    channel: WsChannel,
    client: Option<Arc<WebSocketClient>>,
    cmd_rx: UnboundedReceiver<HandlerCommand>,
    raw_rx: UnboundedReceiver<(u64, Message)>,
    out_tx: UnboundedSender<PolymarketWsMessage>,
    credential: Option<Credential>,
    subscriptions: SubscriptionState,
    discovery_subscribed: Arc<AtomicBool>,
    initial_market_replay: Option<(Vec<String>, u64)>,
    auth_tracker: AuthTracker,
    // True once SubscribeUser has been explicitly requested by the caller
    user_subscribed: bool,
    market_heartbeat_next: Option<(tokio::time::Instant, u64)>,
    // Assets awaiting first authoritative data, keyed by the connection that wrote the subscribe.
    market_subscription_epochs: AHashMap<String, u64>,
    connection_epoch: u64,
    frames_received: u64,
    pending_sends: VecDeque<PendingSend>,
    // Overflow buffer for batched frames, drained before reading the next raw message
    message_buffer: VecDeque<PolymarketWsMessage>,
    // Whether to include `custom_feature_enabled: true` in the initial subscribe
    subscribe_new_markets: bool,
}

impl FeedHandler {
    #[expect(clippy::too_many_arguments)]
    pub(super) fn new(
        signal: Arc<AtomicBool>,
        channel: WsChannel,
        client: Option<WebSocketClient>,
        cmd_rx: UnboundedReceiver<HandlerCommand>,
        raw_rx: UnboundedReceiver<(u64, Message)>,
        out_tx: UnboundedSender<PolymarketWsMessage>,
        credential: Option<Credential>,
        subscriptions: SubscriptionState,
        discovery_subscribed: Arc<AtomicBool>,
        initial_market_replay: Option<(Vec<String>, u64)>,
        auth_tracker: AuthTracker,
        user_subscribed: bool,
        subscribe_new_markets: bool,
    ) -> Self {
        Self {
            signal,
            channel,
            client: client.map(Arc::new),
            cmd_rx,
            raw_rx,
            out_tx,
            credential,
            subscriptions,
            discovery_subscribed,
            initial_market_replay,
            auth_tracker,
            user_subscribed,
            market_heartbeat_next: None,
            market_subscription_epochs: AHashMap::new(),
            connection_epoch: 0,
            frames_received: 0,
            pending_sends: VecDeque::new(),
            message_buffer: VecDeque::new(),
            subscribe_new_markets,
        }
    }

    pub(super) fn send(&self, msg: PolymarketWsMessage) -> Result<(), String> {
        self.out_tx
            .send(msg)
            .map_err(|e| format!("Failed to send message: {e}"))
    }

    pub(super) fn is_stopped(&self) -> bool {
        self.signal.load(Ordering::Relaxed)
    }

    fn current_epoch(&self) -> Option<u64> {
        self.client.as_ref().map(|client| client.connection_epoch())
    }

    fn has_initial_market_subscribe(&self, epoch: u64) -> bool {
        self.market_heartbeat_next
            .is_some_and(|(_, hb_epoch)| hb_epoch == epoch)
    }

    fn serialize_market_subscribe(
        &self,
        asset_ids: &[String],
        epoch: u64,
    ) -> Result<String, SendError> {
        let payload = if self.has_initial_market_subscribe(epoch) {
            serde_json::to_string(&MarketSubscribeRequest {
                assets_ids: asset_ids.to_vec(),
                operation: "subscribe",
                initial_dump: INITIAL_DUMP,
                custom_feature_enabled: self.subscribe_new_markets,
            })
        } else {
            serde_json::to_string(&MarketInitialSubscribeRequest {
                assets_ids: asset_ids.to_vec(),
                msg_type: "market",
                initial_dump: INITIAL_DUMP,
                custom_feature_enabled: self.subscribe_new_markets,
            })
        };

        payload.map_err(|e| SendError::InvalidInput(e.to_string()))
    }

    fn serialize_market_unsubscribe(asset_ids: &[String]) -> Result<String, SendError> {
        serde_json::to_string(&MarketUnsubscribeRequest {
            assets_ids: asset_ids.to_vec(),
            operation: "unsubscribe",
        })
        .map_err(|e| SendError::InvalidInput(e.to_string()))
    }

    fn has_queued_unsubscribe_for(&self, asset_id: &str) -> bool {
        self.pending_sends.iter().any(|pending| {
            matches!(
                pending,
                PendingSend::Write(PendingWrite {
                    kind: WriteKind::UnsubscribeMarket { asset_ids },
                    ..
                }) if asset_ids.iter().any(|id| id == asset_id)
            )
        })
    }

    fn confirm_market_unsubscribe(&self, asset_ids: &[String]) {
        for id in asset_ids {
            if !self.has_queued_unsubscribe_for(id) {
                self.subscriptions.confirm_unsubscribe(id);
            }
        }
    }

    fn mark_market_subscribe_success(&mut self, asset_ids: &[String], epoch: u64) {
        for id in asset_ids {
            if self.market_subscription_pending(id) && !self.has_queued_unsubscribe_for(id) {
                self.market_subscription_epochs.insert(id.clone(), epoch);
            }
        }

        if !self.has_initial_market_subscribe(epoch) {
            self.schedule_market_heartbeat(epoch);
        }
    }

    fn mark_market_subscribe_failure(&mut self, asset_ids: &[String]) {
        for id in asset_ids {
            self.market_subscription_epochs.remove(id);
            self.subscriptions.mark_failure(id);
        }
    }

    fn queue_subscribe_market(&mut self, asset_ids: Vec<String>, epoch: Option<u64>) {
        for id in &asset_ids {
            self.market_subscription_epochs.remove(id);
            self.subscriptions.mark_subscribe(id);
        }

        self.pending_sends
            .push_back(PendingSend::write(WriteKind::SubscribeMarket {
                asset_ids,
                epoch,
            }));
    }

    fn queue_unsubscribe_market(&mut self, asset_ids: Vec<String>) {
        for id in &asset_ids {
            self.market_subscription_epochs.remove(id);
            self.subscriptions.mark_unsubscribe(id);
        }

        self.recheck_active_cycle_desired();

        // Epoch-bound: a reconnect drops the send instead of buffering it onto
        // the new connection, where the replayed subscription set excludes these assets.
        self.pending_sends
            .push_back(PendingSend::write(WriteKind::UnsubscribeMarket {
                asset_ids,
            }));
    }

    fn market_subscription_desired(&self, asset_id: &str) -> bool {
        self.subscriptions
            .is_subscribed(&Ustr::from(asset_id), &Ustr::from(""))
    }

    fn desired_assets(&self, asset_ids: &[String]) -> Vec<String> {
        asset_ids
            .iter()
            .filter(|id| self.market_subscription_desired(id))
            .cloned()
            .collect()
    }

    fn all_assets_desired(&self, asset_ids: &[String]) -> bool {
        asset_ids
            .iter()
            .all(|id| self.market_subscription_desired(id))
    }

    fn queue_subscribe_user(&mut self) {
        if self.client.is_none() {
            log::warn!("No client available for user subscribe");
            return;
        }

        let Some(cred) = &self.credential else {
            log::error!("User channel subscribe requires credential");
            return;
        };

        let mut req = UserSubscribeRequest {
            auth: PolymarketWsAuth {
                api_key: SecretString::from(cred.api_key_str()),
                secret: cred.api_secret(),
                passphrase: SecretString::from(cred.passphrase()),
            },
            msg_type: "user",
        };

        // Begin auth tracking; discard receiver, state is queried via is_authenticated()
        drop(self.auth_tracker.begin());

        let payload = serde_json::to_string(&req);
        req.zeroize();

        match payload {
            Ok(payload) => {
                self.pending_sends
                    .push_back(PendingSend::write(WriteKind::SubscribeUser(Some(
                        SecretString::from(payload),
                    ))));
            }
            Err(e) => {
                self.auth_tracker.fail(format!("Serialize error: {e}"));
                log::error!("Failed to serialize user subscribe request: {e}");
            }
        }
    }

    fn resubscribe_all(&mut self, connection_epoch: u64) {
        match self.channel {
            WsChannel::Market => {
                let ids = self.subscriptions.reset_after_reconnect();
                if ids.is_empty() && !self.discovery_subscribed.load(Ordering::Relaxed) {
                    return;
                }

                log::info!(
                    "Restoring market subscription state after reconnect: assets={}, discovery={}",
                    ids.len(),
                    self.discovery_subscribed.load(Ordering::Relaxed),
                );
                self.queue_subscribe_market(ids, Some(connection_epoch));
            }
            WsChannel::User => {
                if self.user_subscribed {
                    log::info!("Re-authenticating user channel after reconnect");
                    self.queue_subscribe_user();
                }
            }
        }
    }

    fn parse_messages(&self, text: &str) -> (Vec<PolymarketWsMessage>, bool) {
        // When `subscribe_new_markets` is enabled, Polymarket's WSS periodically
        // sends the plain-text string "NO NEW ASSETS" as a heartbeat/ack.
        if text == "NO NEW ASSETS" {
            return (vec![], false);
        }

        // Reply to the application-level `PING` heartbeat, which is not JSON
        if text == "PONG" {
            return (vec![], false);
        }

        match self.channel {
            WsChannel::Market => {
                if text.trim_ascii_start().starts_with('[')
                    && let Ok(msgs) = serde_json::from_str::<Vec<&RawValue>>(text)
                {
                    let mut had_error = false;
                    let parsed = msgs
                        .into_iter()
                        .filter_map(|raw| match MarketWsMessage::parse(raw.get()) {
                            Ok(msg) => Some(PolymarketWsMessage::Market(msg)),
                            Err(e) => {
                                had_error = true;
                                log::warn!("Failed to parse market WS batch element: {e}");
                                None
                            }
                        })
                        .collect();
                    (parsed, had_error)
                } else {
                    match MarketWsMessage::parse(text) {
                        Ok(msg) => (vec![PolymarketWsMessage::Market(msg)], false),
                        Err(e) => {
                            log::warn!(
                                "Failed to parse market WS message: {e}; payload={}",
                                sanitize_error_text(text)
                            );
                            (vec![], true)
                        }
                    }
                }
            }
            WsChannel::User => {
                let msgs = if let Ok(msgs) = UserWsMessage::parse_batch(text) {
                    msgs.into_iter().map(PolymarketWsMessage::User).collect()
                } else {
                    match UserWsMessage::parse(text) {
                        Ok(msg) => vec![PolymarketWsMessage::User(msg)],
                        Err(_) if UserWsMessage::has_unrecognized_event_type(text) => {
                            log::debug!("Skipped user WS message with an unrecognized event_type");
                            vec![]
                        }
                        Err(e) => {
                            log::warn!(
                                "Failed to parse user WS message: {e}; payload={}",
                                sanitize_error_text(text)
                            );
                            vec![]
                        }
                    }
                };
                (msgs, false)
            }
        }
    }

    pub(super) async fn next(&mut self) -> Option<PolymarketWsMessage> {
        if let Some((asset_ids, connection_epoch)) = self.initial_market_replay.take() {
            self.queue_subscribe_market(asset_ids, Some(connection_epoch));
        }

        loop {
            if let Some(msg) = self.message_buffer.pop_front() {
                return Some(msg);
            }

            self.prepare_front_pending_send();

            if let Some(msg) = self.message_buffer.pop_front() {
                return Some(msg);
            }

            let market_heartbeat_next = self.market_heartbeat_next;
            let event = if let Some(pending) = self.pending_sends.front_mut() {
                tokio::select! {
                    biased;
                    result = pending.poll_outcome() => LoopEvent::SendDone(result),
                    input = receive_input(&mut self.cmd_rx, &mut self.raw_rx, market_heartbeat_next) => input,
                }
            } else {
                receive_input(&mut self.cmd_rx, &mut self.raw_rx, market_heartbeat_next).await
            };

            match event {
                LoopEvent::SendDone(result) => self.advance_pending_send(result),
                LoopEvent::Heartbeat(connection_epoch) => {
                    let has_pending_heartbeat = self.pending_sends.iter().any(|pending| {
                        matches!(
                            pending,
                            PendingSend::Write(PendingWrite {
                                kind: WriteKind::Heartbeat(_),
                                ..
                            })
                        )
                    });

                    if !has_pending_heartbeat {
                        self.pending_sends
                            .push_back(PendingSend::write(WriteKind::Heartbeat(connection_epoch)));
                    }
                    self.schedule_market_heartbeat(connection_epoch);
                }
                LoopEvent::Command(cmd) => match cmd {
                    HandlerCommand::SetClient(client) => {
                        log::debug!("Setting WebSocket client in handler");
                        self.client = Some(Arc::new(client));
                    }
                    HandlerCommand::Disconnect => {
                        log::debug!("Handler received disconnect command");
                        self.abort_pending_sends(false);

                        if let Some(ref client) = self.client {
                            client.disconnect().await;
                        }
                        self.signal.store(true, Ordering::SeqCst);
                        return None;
                    }
                    HandlerCommand::SubscribeMarket(ids) => {
                        if self.subscribe_new_markets && ids.is_empty() {
                            self.discovery_subscribed.store(true, Ordering::Relaxed);
                        }
                        self.queue_subscribe_market(ids, None);
                    }
                    HandlerCommand::UnsubscribeMarket(ids) => self.queue_unsubscribe_market(ids),
                    HandlerCommand::CycleMarketSubscription {
                        asset_ids,
                        cancel,
                        responder,
                        gate,
                    } => {
                        if cancel.is_cancelled() {
                            let _ = responder.send(CycleMarketOutcome::Cancelled);
                        } else if !self.all_assets_desired(&asset_ids) {
                            let _ = responder.send(CycleMarketOutcome::NotDesired);
                        } else {
                            self.pending_sends.push_back(PendingSend::Cycle(Box::new(
                                PendingCycle {
                                    asset_ids,
                                    cancel,
                                    responder,
                                    gate,
                                    stage: CycleStage::Queued,
                                },
                            )));
                        }
                    }
                    HandlerCommand::SubscribeUser => {
                        self.user_subscribed = true;
                        self.queue_subscribe_user();
                    }
                },
                LoopEvent::Frame(connection_epoch, raw) => {
                    self.frames_received += 1;

                    if connection_epoch < self.connection_epoch {
                        continue;
                    }

                    match raw {
                        Message::Text(text) => {
                            if text == RECONNECTED {
                                self.handle_reconnected(connection_epoch);
                                return Some(PolymarketWsMessage::Reconnected { shard_id: None });
                            }

                            let (msgs, had_parse_error) = self.parse_messages(&text);
                            let msgs = if self.channel == WsChannel::Market {
                                let msgs = self.intercept_early_market_messages(
                                    connection_epoch,
                                    msgs,
                                    had_parse_error,
                                );
                                self.confirm_market_subscriptions(connection_epoch, &msgs);
                                msgs
                            } else {
                                // Receiving any user-channel data confirms the server accepted the
                                // credentials; mark auth as successful on the first delivery.
                                if !msgs.is_empty() {
                                    self.auth_tracker.succeed();
                                }
                                msgs
                            };

                            if msgs.is_empty() {
                                continue;
                            }

                            // Buffer msgs[1..] so they are returned in order on subsequent
                            // next() calls; returning first directly preserves 0,1,2,...,n order
                            let mut iter = msgs.into_iter();
                            let first = iter.next().unwrap();
                            self.message_buffer.extend(iter);
                            return Some(first);
                        }
                        Message::Ping(data) => {
                            if let Some(ref client) = self.client
                                && let Err(e) = client.send_pong(data.to_vec()).await
                            {
                                log::warn!("Failed to send pong: {e}");
                            }
                        }
                        Message::Close(_) => {
                            log::debug!("WebSocket close frame received");
                            self.abort_pending_sends(false);
                            return None;
                        }
                        _ => {}
                    }
                }
                LoopEvent::Closed => {
                    self.abort_pending_sends(false);
                    return None;
                }
            }
        }
    }

    fn schedule_market_heartbeat(&mut self, connection_epoch: u64) {
        self.market_heartbeat_next = Some((
            tokio::time::Instant::now() + Duration::from_secs(POLYMARKET_HEARTBEAT_SECS),
            connection_epoch,
        ));
    }

    fn confirm_market_subscriptions(
        &mut self,
        connection_epoch: u64,
        messages: &[PolymarketWsMessage],
    ) {
        for message in messages {
            let asset_id = match message {
                PolymarketWsMessage::Market(MarketWsMessage::Book(book)) => &book.asset_id,
                PolymarketWsMessage::Market(MarketWsMessage::LastTradePrice(trade)) => {
                    &trade.asset_id
                }
                _ => continue,
            };

            let was_sent_on_connection = self
                .market_subscription_epochs
                .get(asset_id.as_str())
                .is_some_and(|epoch| *epoch == connection_epoch);

            if was_sent_on_connection && self.market_subscription_pending(asset_id.as_str()) {
                self.subscriptions.confirm_subscribe(asset_id.as_str());
                self.market_subscription_epochs.remove(asset_id.as_str());
            }
        }
    }

    fn market_subscription_pending(&self, asset_id: &str) -> bool {
        let channel_level = Ustr::from("");
        let asset_id = Ustr::from(asset_id);
        self.subscriptions
            .pending_subscribe()
            .get(&asset_id)
            .is_some_and(|symbols| symbols.contains(&channel_level))
    }

    fn restore_or_finish_cycle(
        &mut self,
        mut cycle: Box<PendingCycle>,
        epoch: u64,
        outcome: CycleMarketOutcome,
    ) {
        let desired = self.desired_assets(&cycle.asset_ids);
        let Some(client) = self
            .client
            .clone()
            .filter(|client| !desired.is_empty() && client.connection_epoch() == epoch)
        else {
            if !desired.is_empty() {
                self.mark_market_subscribe_failure(&desired);
            }
            let _ = cycle.responder.send(outcome);
            return;
        };

        for id in &desired {
            self.market_subscription_epochs.remove(id);
            self.subscriptions.mark_subscribe(id);
        }

        let payload = match self.serialize_market_subscribe(&desired, epoch) {
            Ok(payload) => payload,
            Err(e) => {
                log::warn!("Failed to restore market subscription after cycle abort: {e}");
                self.mark_market_subscribe_failure(&desired);
                let _ = cycle.responder.send(outcome);
                return;
            }
        };

        cycle.stage = CycleStage::Restoring {
            epoch,
            asset_ids: desired,
            outcome,
            send: send_on_epoch(client, payload, epoch),
        };
        self.pending_sends.push_front(PendingSend::Cycle(cycle));
    }

    fn finish_cycle_with_early(
        &mut self,
        cycle: PendingCycle,
        epoch: u64,
        early: EarlySnapshotBuffer,
    ) {
        if early.lost {
            let _ = cycle.responder.send(CycleMarketOutcome::SnapshotLost);
            return;
        }

        cycle.gate.open();

        if !early.messages.is_empty() {
            self.confirm_market_subscriptions(epoch, &early.messages);
            self.message_buffer.extend(early.messages);
        }
        let _ = cycle.responder.send(CycleMarketOutcome::Completed);
    }

    fn abort_in_flight_leg2_subscribe(
        &mut self,
        mut cycle: Box<PendingCycle>,
        epoch: u64,
        outcome: CycleMarketOutcome,
        send: WriteFuture,
    ) {
        let desired = self.desired_assets(&cycle.asset_ids);

        if self.current_epoch() == Some(epoch) && !desired.is_empty() {
            cycle.stage = CycleStage::Restoring {
                epoch,
                asset_ids: cycle.asset_ids.clone(),
                outcome,
                send,
            };
            self.pending_sends.push_front(PendingSend::Cycle(cycle));
        } else {
            let _ = cycle.responder.send(outcome);

            if self.current_epoch() == Some(epoch) {
                self.pending_sends
                    .push_front(PendingSend::in_flight_subscribe(
                        cycle.asset_ids,
                        epoch,
                        send,
                    ));
            } else {
                self.mark_market_subscribe_failure(&cycle.asset_ids);
            }
        }
    }

    fn recheck_active_cycle_desired(&mut self) {
        let should_abort = match self.pending_sends.front() {
            Some(PendingSend::Cycle(cycle)) => match &cycle.stage {
                CycleStage::Leg1 { .. } | CycleStage::Leg2 { .. } | CycleStage::Draining { .. } => {
                    !self.all_assets_desired(&cycle.asset_ids)
                }
                CycleStage::Restoring { asset_ids, .. } => asset_ids
                    .iter()
                    .all(|id| !self.market_subscription_desired(id)),
                CycleStage::Queued => false,
            },
            _ => false,
        };

        if should_abort && let Some(PendingSend::Cycle(mut cycle)) = self.pending_sends.pop_front()
        {
            let outcome = if cycle.cancel.is_cancelled() {
                CycleMarketOutcome::Cancelled
            } else {
                CycleMarketOutcome::NotDesired
            };

            match std::mem::replace(&mut cycle.stage, CycleStage::Queued) {
                CycleStage::Leg1 { epoch, .. } => {
                    self.restore_or_finish_cycle(cycle, epoch, outcome);
                }
                CycleStage::Leg2 { epoch, send, .. } => {
                    self.abort_in_flight_leg2_subscribe(cycle, epoch, outcome, send);
                }
                CycleStage::Draining { .. } => {
                    let _ = cycle.responder.send(outcome);
                }
                CycleStage::Restoring {
                    epoch,
                    asset_ids,
                    outcome: restore_outcome,
                    send,
                } => {
                    let _ = cycle.responder.send(restore_outcome);

                    if self.current_epoch() == Some(epoch) {
                        self.pending_sends
                            .push_front(PendingSend::in_flight_subscribe(asset_ids, epoch, send));
                    }
                }
                CycleStage::Queued => {}
            }
        }

        let mut idx = 0;

        while idx < self.pending_sends.len() {
            let remove = matches!(
                &self.pending_sends[idx],
                PendingSend::Cycle(cycle)
                    if matches!(cycle.stage, CycleStage::Queued)
                        && !self.all_assets_desired(&cycle.asset_ids)
            );

            if remove {
                if let Some(PendingSend::Cycle(cycle)) = self.pending_sends.remove(idx) {
                    let outcome = if cycle.cancel.is_cancelled() {
                        CycleMarketOutcome::Cancelled
                    } else {
                        CycleMarketOutcome::NotDesired
                    };
                    let _ = cycle.responder.send(outcome);
                }
            } else {
                idx += 1;
            }
        }
    }

    fn prepare_front_pending_send(&mut self) {
        while self.message_buffer.is_empty() {
            match self.pending_sends.front() {
                Some(PendingSend::Write(write)) if write.send.is_none() => {
                    let Some(PendingSend::Write(write)) = self.pending_sends.pop_front() else {
                        unreachable!();
                    };

                    if let Some(started) = self.start_pending_write(write) {
                        self.pending_sends.push_front(PendingSend::Write(started));
                        break;
                    }
                }
                Some(PendingSend::Cycle(cycle)) if matches!(cycle.stage, CycleStage::Queued) => {
                    let Some(PendingSend::Cycle(cycle)) = self.pending_sends.pop_front() else {
                        unreachable!();
                    };

                    if let Some(started) = self.start_cycle(cycle) {
                        self.pending_sends.push_front(PendingSend::Cycle(started));
                        break;
                    }
                }
                Some(PendingSend::Cycle(cycle)) => {
                    let CycleStage::Draining {
                        epoch,
                        through,
                        ref early,
                    } = cycle.stage
                    else {
                        break;
                    };

                    let outcome = if cycle.cancel.is_cancelled() {
                        Some(CycleMarketOutcome::Cancelled)
                    } else if !self.all_assets_desired(&cycle.asset_ids) {
                        Some(CycleMarketOutcome::NotDesired)
                    } else if self.current_epoch() != Some(epoch) {
                        Some(CycleMarketOutcome::ConnectionChanged)
                    } else if !early.lost && self.frames_received < through {
                        break;
                    } else {
                        None
                    };

                    let Some(PendingSend::Cycle(mut cycle)) = self.pending_sends.pop_front() else {
                        unreachable!();
                    };

                    if let Some(outcome) = outcome {
                        let _ = cycle.responder.send(outcome);
                    } else if let CycleStage::Draining { epoch, early, .. } =
                        std::mem::replace(&mut cycle.stage, CycleStage::Queued)
                    {
                        self.finish_cycle_with_early(*cycle, epoch, early);
                    }
                }
                _ => break,
            }
        }
    }

    fn start_pending_write(&mut self, mut write: PendingWrite) -> Option<PendingWrite> {
        let Some(client) = self.client.clone() else {
            match &write.kind {
                WriteKind::SubscribeMarket { asset_ids, .. } => {
                    log::warn!("No client available for market subscribe");
                    self.mark_market_subscribe_failure(asset_ids);
                }
                WriteKind::UnsubscribeMarket { asset_ids, .. } => {
                    log::warn!("No client available for market unsubscribe");

                    for id in asset_ids {
                        self.market_subscription_epochs.remove(id);
                    }
                    self.confirm_market_unsubscribe(asset_ids);
                }
                WriteKind::SubscribeUser(_) => log::warn!("No client available for user subscribe"),
                WriteKind::Heartbeat(_) => {}
            }
            return None;
        };

        let send: WriteFuture = match &mut write.kind {
            WriteKind::SubscribeMarket { asset_ids, epoch } => {
                let epoch = epoch.unwrap_or(self.connection_epoch);

                if client.connection_epoch() != epoch {
                    self.mark_market_subscribe_failure(asset_ids);
                    return None;
                }

                let payload = match self.serialize_market_subscribe(asset_ids, epoch) {
                    Ok(payload) => payload,
                    Err(e) => {
                        log::error!("Failed to send market subscribe: {e}");
                        self.mark_market_subscribe_failure(asset_ids);
                        return None;
                    }
                };
                write.epoch = epoch;
                send_on_epoch(client, payload, epoch)
            }
            WriteKind::UnsubscribeMarket { asset_ids } => {
                for id in asset_ids.iter() {
                    self.market_subscription_epochs.remove(id);
                }

                let epoch = self.connection_epoch;

                if client.connection_epoch() != epoch {
                    log::debug!(
                        "Dropped market unsubscribe during reconnect; replay excludes the assets"
                    );
                    self.confirm_market_unsubscribe(asset_ids);
                    return None;
                }

                let payload = match Self::serialize_market_unsubscribe(asset_ids) {
                    Ok(payload) => payload,
                    Err(e) => {
                        log::error!("Failed to send market unsubscribe: {e}");
                        self.confirm_market_unsubscribe(asset_ids);
                        return None;
                    }
                };
                write.epoch = epoch;
                send_on_epoch(client, payload, epoch)
            }
            WriteKind::Heartbeat(epoch) => {
                let epoch = *epoch;
                if client.connection_epoch() != epoch {
                    return None;
                }
                write.epoch = epoch;
                send_on_epoch(client, POLYMARKET_HEARTBEAT_PAYLOAD.to_string(), epoch)
            }
            WriteKind::SubscribeUser(payload) => {
                let payload = payload.take()?;
                Box::pin(async move {
                    // auth_tracker.succeed() is NOT called here; sending the request only
                    // confirms delivery to the server, not that the credentials were accepted.
                    client
                        .send_text(payload.expose_secret().to_owned(), None)
                        .await
                })
            }
        };

        write.send = Some(send);
        Some(write)
    }

    fn start_cycle(&self, mut cycle: Box<PendingCycle>) -> Option<Box<PendingCycle>> {
        if cycle.cancel.is_cancelled() {
            let _ = cycle.responder.send(CycleMarketOutcome::Cancelled);
            return None;
        }

        let Some(client) = self.client.clone() else {
            let _ = cycle
                .responder
                .send(CycleMarketOutcome::SendFailed(SendError::Closed));
            return None;
        };

        if !self.all_assets_desired(&cycle.asset_ids) {
            let _ = cycle.responder.send(CycleMarketOutcome::NotDesired);
            return None;
        }

        let epoch = self.connection_epoch;

        if client.connection_epoch() != epoch {
            let _ = cycle.responder.send(CycleMarketOutcome::ConnectionChanged);
            return None;
        }

        let payload = match Self::serialize_market_unsubscribe(&cycle.asset_ids) {
            Ok(payload) => payload,
            Err(e) => {
                let _ = cycle.responder.send(CycleMarketOutcome::SendFailed(e));
                return None;
            }
        };

        cycle.stage = CycleStage::Leg1 {
            epoch,
            send: send_on_epoch(client, payload, epoch),
        };
        Some(cycle)
    }

    fn advance_pending_send(&mut self, result: Option<Result<(), SendError>>) {
        match self.pending_sends.pop_front() {
            Some(PendingSend::Write(write)) => {
                let Some(result) = result else { return };
                match write.kind {
                    WriteKind::SubscribeMarket { asset_ids, .. } => match result {
                        Ok(()) => self.mark_market_subscribe_success(&asset_ids, write.epoch),
                        Err(e) => {
                            log::error!("Failed to send market subscribe: {e}");
                            self.mark_market_subscribe_failure(&asset_ids);
                        }
                    },
                    WriteKind::UnsubscribeMarket { asset_ids, .. } => {
                        match result {
                            Ok(()) => {}
                            Err(SendError::ConnectionChanged) => log::debug!(
                                "Dropped market unsubscribe during reconnect; replay excludes the assets"
                            ),
                            Err(e) => log::error!("Failed to send market unsubscribe: {e}"),
                        }
                        self.confirm_market_unsubscribe(&asset_ids);
                    }
                    WriteKind::Heartbeat(_) => {
                        if let Err(e) = result {
                            log::debug!("Failed to send market heartbeat: {e}");
                        }
                    }
                    WriteKind::SubscribeUser(_) => {
                        if let Err(e) = result {
                            self.auth_tracker.fail(e.to_string());
                            log::error!("Failed to send user subscribe: {e}");
                        }
                    }
                }
            }
            Some(PendingSend::Cycle(cycle)) => self.advance_cycle(cycle, result),
            None => {}
        }
    }

    fn advance_cycle(
        &mut self,
        mut cycle: Box<PendingCycle>,
        result: Option<Result<(), SendError>>,
    ) {
        match std::mem::replace(&mut cycle.stage, CycleStage::Queued) {
            CycleStage::Leg1 { epoch, .. } => {
                match result {
                    Some(Ok(()) | Err(SendError::WriteTimeout)) => {}
                    Some(Err(SendError::ConnectionChanged)) => {
                        let _ = cycle.responder.send(CycleMarketOutcome::ConnectionChanged);
                        return;
                    }
                    Some(Err(e)) => {
                        let _ = cycle.responder.send(CycleMarketOutcome::SendFailed(e));
                        return;
                    }
                    None => {
                        self.restore_or_finish_cycle(cycle, epoch, CycleMarketOutcome::Cancelled);
                        return;
                    }
                }

                if cycle.cancel.is_cancelled() {
                    self.restore_or_finish_cycle(cycle, epoch, CycleMarketOutcome::Cancelled);
                    return;
                }

                if !self.all_assets_desired(&cycle.asset_ids) {
                    self.restore_or_finish_cycle(cycle, epoch, CycleMarketOutcome::NotDesired);
                    return;
                }

                let Some(client) = self.client.clone() else {
                    self.mark_market_subscribe_failure(&cycle.asset_ids);
                    let _ = cycle
                        .responder
                        .send(CycleMarketOutcome::SendFailed(SendError::Closed));
                    return;
                };

                if client.connection_epoch() != epoch {
                    self.mark_market_subscribe_failure(&cycle.asset_ids);
                    let _ = cycle.responder.send(CycleMarketOutcome::ConnectionChanged);
                    return;
                }

                for id in &cycle.asset_ids {
                    self.market_subscription_epochs.remove(id);
                    self.subscriptions.mark_subscribe(id);
                }

                let payload = match self.serialize_market_subscribe(&cycle.asset_ids, epoch) {
                    Ok(payload) => payload,
                    Err(e) => {
                        self.mark_market_subscribe_failure(&cycle.asset_ids);
                        let _ = cycle.responder.send(CycleMarketOutcome::SendFailed(e));
                        return;
                    }
                };

                let frames_before_write = self.frames_received + self.raw_rx.len() as u64;
                let early = EarlySnapshotBuffer::new(epoch, frames_before_write, &cycle.asset_ids);
                cycle.stage = CycleStage::Leg2 {
                    epoch,
                    send: send_on_epoch(client, payload, epoch),
                    early,
                };
                self.pending_sends.push_front(PendingSend::Cycle(cycle));
            }
            CycleStage::Leg2 { epoch, send, early } => match result {
                Some(Ok(())) => {
                    if self.current_epoch() != Some(epoch) {
                        self.mark_market_subscribe_failure(&cycle.asset_ids);
                        let _ = cycle.responder.send(CycleMarketOutcome::ConnectionChanged);
                        return;
                    }

                    self.mark_market_subscribe_success(&cycle.asset_ids, epoch);

                    if cycle.cancel.is_cancelled() {
                        let _ = cycle.responder.send(CycleMarketOutcome::Cancelled);
                        return;
                    }

                    if !self.all_assets_desired(&cycle.asset_ids) {
                        let _ = cycle.responder.send(CycleMarketOutcome::NotDesired);
                        return;
                    }

                    let queued_frames = self.raw_rx.len();
                    if !early.lost && queued_frames > 0 {
                        cycle.stage = CycleStage::Draining {
                            epoch,
                            through: self.frames_received + queued_frames as u64,
                            early,
                        };
                        self.pending_sends.push_front(PendingSend::Cycle(cycle));
                        return;
                    }

                    self.finish_cycle_with_early(*cycle, epoch, early);
                }
                Some(Err(SendError::ConnectionChanged)) => {
                    self.mark_market_subscribe_failure(&cycle.asset_ids);
                    let _ = cycle.responder.send(CycleMarketOutcome::ConnectionChanged);
                }
                None => {
                    self.abort_in_flight_leg2_subscribe(
                        cycle,
                        epoch,
                        CycleMarketOutcome::Cancelled,
                        send,
                    );
                }
                Some(Err(e)) => {
                    self.mark_market_subscribe_failure(&cycle.asset_ids);
                    let outcome = if cycle.cancel.is_cancelled() {
                        CycleMarketOutcome::Cancelled
                    } else if !self.all_assets_desired(&cycle.asset_ids) {
                        CycleMarketOutcome::NotDesired
                    } else if self.current_epoch() != Some(epoch) {
                        let _ = cycle.responder.send(CycleMarketOutcome::ConnectionChanged);
                        return;
                    } else {
                        CycleMarketOutcome::SendFailed(e)
                    };
                    self.restore_or_finish_cycle(cycle, epoch, outcome);
                }
            },
            CycleStage::Draining { .. } => {
                let _ = cycle.responder.send(CycleMarketOutcome::Cancelled);
            }
            CycleStage::Restoring {
                epoch,
                asset_ids,
                outcome,
                ..
            } => {
                if let Some(result) = result {
                    match result {
                        Ok(()) => self.mark_market_subscribe_success(&asset_ids, epoch),
                        Err(e) => {
                            log::warn!(
                                "Failed to restore market subscription after cycle abort: {e}"
                            );
                            self.mark_market_subscribe_failure(&asset_ids);
                        }
                    }
                }
                let _ = cycle.responder.send(outcome);
            }
            CycleStage::Queued => {}
        }
    }

    fn abort_pending_sends(&mut self, reconnecting: bool) {
        while let Some(pending) = self.pending_sends.pop_front() {
            match pending {
                PendingSend::Write(write) => match write.kind {
                    WriteKind::SubscribeMarket { asset_ids, .. } => {
                        self.mark_market_subscribe_failure(&asset_ids);
                    }
                    WriteKind::UnsubscribeMarket { asset_ids, .. } => {
                        self.confirm_market_unsubscribe(&asset_ids);
                    }
                    WriteKind::SubscribeUser(_) if !reconnecting => {
                        self.auth_tracker.fail("WebSocket client disconnected");
                    }
                    WriteKind::Heartbeat(_) | WriteKind::SubscribeUser(_) => {}
                },
                PendingSend::Cycle(cycle) => {
                    let outcome = match cycle.stage {
                        CycleStage::Restoring {
                            asset_ids, outcome, ..
                        } => {
                            self.mark_market_subscribe_failure(&asset_ids);
                            outcome
                        }
                        stage => {
                            if matches!(stage, CycleStage::Leg1 { .. } | CycleStage::Leg2 { .. }) {
                                self.mark_market_subscribe_failure(&cycle.asset_ids);
                            }

                            if cycle.cancel.is_cancelled() {
                                CycleMarketOutcome::Cancelled
                            } else if reconnecting {
                                CycleMarketOutcome::ConnectionChanged
                            } else {
                                CycleMarketOutcome::SendFailed(SendError::Closed)
                            }
                        }
                    };
                    let _ = cycle.responder.send(outcome);
                }
            }
        }
    }

    fn handle_reconnected(&mut self, connection_epoch: u64) {
        self.connection_epoch = connection_epoch;
        self.abort_pending_sends(true);
        self.market_heartbeat_next = None;
        self.market_subscription_epochs.clear();
        self.resubscribe_all(connection_epoch);
    }

    fn has_gated_cycle_for(&self, connection_epoch: u64, asset_id: Ustr) -> bool {
        self.pending_sends.iter().any(|pending| {
            let PendingSend::Cycle(cycle) = pending else {
                return false;
            };

            if cycle.cancel.is_cancelled() {
                return false;
            }

            match &cycle.stage {
                CycleStage::Queued => {
                    self.connection_epoch == connection_epoch
                        && cycle.asset_ids.iter().any(|id| id == asset_id.as_str())
                        && self.all_assets_desired(&cycle.asset_ids)
                }
                CycleStage::Leg1 { epoch, .. } => {
                    *epoch == connection_epoch
                        && cycle.asset_ids.iter().any(|id| id == asset_id.as_str())
                        && self.all_assets_desired(&cycle.asset_ids)
                }
                CycleStage::Restoring {
                    epoch,
                    asset_ids,
                    outcome: CycleMarketOutcome::SendFailed(_),
                    ..
                } => {
                    *epoch == connection_epoch
                        && asset_ids.iter().any(|id| id == asset_id.as_str())
                        && self.market_subscription_desired(asset_id.as_str())
                }
                _ => false,
            }
        })
    }

    fn intercept_early_market_messages(
        &mut self,
        connection_epoch: u64,
        msgs: Vec<PolymarketWsMessage>,
        had_parse_error: bool,
    ) -> Vec<PolymarketWsMessage> {
        if self.pending_sends.is_empty() {
            return msgs;
        }

        let frames_received = self.frames_received;

        let mut msgs = if let Some(PendingSend::Cycle(cycle)) = self.pending_sends.front_mut()
            && let CycleStage::Leg2 { early, .. } | CycleStage::Draining { early, .. } =
                &mut cycle.stage
        {
            let emitted = msgs
                .into_iter()
                .filter_map(|msg| early.process(connection_epoch, frames_received, msg))
                .collect();

            if had_parse_error {
                early.invalidate_buffered(connection_epoch, frames_received);
            }

            emitted
        } else {
            msgs
        };

        msgs.retain(|msg| {
            !matches!(
                msg,
                PolymarketWsMessage::Market(MarketWsMessage::Book(book))
                    if self.has_gated_cycle_for(connection_epoch, book.asset_id)
            )
        });
        msgs
    }
}

type WriteFuture = BoxFuture<'static, Result<(), SendError>>;

fn send_on_epoch(client: Arc<WebSocketClient>, payload: String, epoch: u64) -> WriteFuture {
    Box::pin(async move { client.send_text_on_connection(payload, None, epoch).await })
}

enum WriteKind {
    SubscribeMarket {
        asset_ids: Vec<String>,
        epoch: Option<u64>,
    },
    UnsubscribeMarket {
        asset_ids: Vec<String>,
    },
    Heartbeat(u64),
    SubscribeUser(Option<SecretString>),
}

struct PendingWrite {
    kind: WriteKind,
    epoch: u64,
    send: Option<WriteFuture>,
}

enum CycleStage {
    Queued,
    Leg1 {
        epoch: u64,
        send: WriteFuture,
    },
    Leg2 {
        epoch: u64,
        send: WriteFuture,
        early: EarlySnapshotBuffer,
    },
    Draining {
        epoch: u64,
        through: u64,
        early: EarlySnapshotBuffer,
    },
    Restoring {
        epoch: u64,
        asset_ids: Vec<String>,
        outcome: CycleMarketOutcome,
        send: WriteFuture,
    },
}

struct PendingCycle {
    asset_ids: Vec<String>,
    cancel: CancellationToken,
    responder: tokio::sync::oneshot::Sender<CycleMarketOutcome>,
    gate: SnapshotGate,
    stage: CycleStage,
}

enum PendingSend {
    Write(PendingWrite),
    Cycle(Box<PendingCycle>),
}

impl PendingSend {
    const fn write(kind: WriteKind) -> Self {
        Self::Write(PendingWrite {
            kind,
            epoch: 0,
            send: None,
        })
    }

    fn in_flight_subscribe(asset_ids: Vec<String>, epoch: u64, send: WriteFuture) -> Self {
        Self::Write(PendingWrite {
            kind: WriteKind::SubscribeMarket {
                asset_ids,
                epoch: Some(epoch),
            },
            epoch,
            send: Some(send),
        })
    }

    async fn poll_outcome(&mut self) -> Option<Result<(), SendError>> {
        match self {
            Self::Write(PendingWrite {
                send: Some(send), ..
            }) => Some(send.await),
            Self::Cycle(cycle) => match &mut cycle.stage {
                CycleStage::Leg1 { send, .. } | CycleStage::Leg2 { send, .. } => {
                    tokio::select! {
                        biased;
                        () = cycle.cancel.cancelled() => None,
                        result = send => Some(result),
                    }
                }
                CycleStage::Draining { .. } => {
                    cycle.cancel.cancelled().await;
                    None
                }
                CycleStage::Restoring { send, .. } => Some(send.await),
                CycleStage::Queued => std::future::pending().await,
            },
            Self::Write(PendingWrite { send: None, .. }) => std::future::pending().await,
        }
    }
}

enum AssetPrefixState {
    Waiting,
    Buffered { messages: usize, entries: usize },
}

struct EarlySnapshotBuffer {
    epoch: u64,
    frames_before_write: u64,
    assets: Vec<(Ustr, AssetPrefixState)>,
    messages: Vec<PolymarketWsMessage>,
    lost: bool,
}

impl EarlySnapshotBuffer {
    fn new(epoch: u64, frames_before_write: u64, asset_ids: &[String]) -> Self {
        let mut assets = Vec::with_capacity(asset_ids.len());
        for id in asset_ids {
            let asset_id = Ustr::from(id.as_str());
            if !assets.iter().any(|(existing, _)| *existing == asset_id) {
                assets.push((asset_id, AssetPrefixState::Waiting));
            }
        }

        Self {
            epoch,
            frames_before_write,
            assets,
            messages: Vec::new(),
            lost: false,
        }
    }

    fn mark_lost(&mut self) {
        self.lost = true;
        self.messages.clear();
    }

    fn invalidate_buffered(&mut self, frame_epoch: u64, frames_received: u64) {
        if frame_epoch == self.epoch
            && frames_received > self.frames_before_write
            && !self.lost
            && self
                .assets
                .iter()
                .any(|(_, state)| matches!(state, AssetPrefixState::Buffered { .. }))
        {
            self.mark_lost();
        }
    }

    fn is_buffered_asset(&self, asset_id: Ustr) -> bool {
        !self.lost
            && self.assets.iter().any(|(id, state)| {
                *id == asset_id && matches!(state, AssetPrefixState::Buffered { .. })
            })
    }

    fn push_price_change(&mut self, asset_id: Ustr, quotes: PolymarketQuotes) {
        if self.lost {
            return;
        }

        let added = quotes.price_changes.len();

        if let Some((_, AssetPrefixState::Buffered { messages, entries })) =
            self.assets.iter_mut().find(|(id, _)| *id == asset_id)
            && *messages < BOOK_PREFIX_MESSAGES_MAX
            && entries.saturating_add(added) <= BOOK_PREFIX_ENTRIES_MAX
        {
            *messages += 1;
            *entries += added;
            self.messages
                .push(PolymarketWsMessage::Market(MarketWsMessage::PriceChange(
                    quotes,
                )));
        } else {
            self.mark_lost();
        }
    }

    fn process(
        &mut self,
        frame_epoch: u64,
        frames_received: u64,
        msg: PolymarketWsMessage,
    ) -> Option<PolymarketWsMessage> {
        if frame_epoch != self.epoch {
            return Some(msg);
        }

        let PolymarketWsMessage::Market(market_msg) = msg else {
            return Some(msg);
        };

        match market_msg {
            MarketWsMessage::Book(book) => {
                let Some((_, state)) = self.assets.iter_mut().find(|(id, _)| *id == book.asset_id)
                else {
                    return Some(PolymarketWsMessage::Market(MarketWsMessage::Book(book)));
                };

                if frames_received <= self.frames_before_write || self.lost {
                    return None;
                }

                let entries = book.bids.len().saturating_add(book.asks.len());
                if matches!(state, AssetPrefixState::Waiting) && entries <= BOOK_PREFIX_ENTRIES_MAX
                {
                    *state = AssetPrefixState::Buffered {
                        messages: 1,
                        entries,
                    };
                    self.messages
                        .push(PolymarketWsMessage::Market(MarketWsMessage::Book(book)));
                } else {
                    self.mark_lost();
                }

                None
            }
            MarketWsMessage::PriceChange(quotes) => {
                if frames_received <= self.frames_before_write
                    || self.lost
                    || !quotes
                        .price_changes
                        .iter()
                        .any(|change| self.is_buffered_asset(change.asset_id))
                {
                    return Some(PolymarketWsMessage::Market(MarketWsMessage::PriceChange(
                        quotes,
                    )));
                }

                let market = quotes.market;
                let timestamp = quotes.timestamp;
                let mut immediate = Vec::new();
                let mut buffered: Vec<(Ustr, Vec<PolymarketQuote>)> = Vec::new();

                for change in quotes.price_changes {
                    if self.is_buffered_asset(change.asset_id) {
                        if let Some((_, group)) =
                            buffered.iter_mut().find(|(id, _)| *id == change.asset_id)
                        {
                            group.push(change);
                        } else {
                            buffered.push((change.asset_id, vec![change]));
                        }
                    } else {
                        immediate.push(change);
                    }
                }

                for (asset_id, price_changes) in buffered {
                    self.push_price_change(
                        asset_id,
                        PolymarketQuotes {
                            market,
                            price_changes,
                            timestamp: timestamp.clone(),
                        },
                    );
                }

                (!immediate.is_empty()).then_some(PolymarketWsMessage::Market(
                    MarketWsMessage::PriceChange(PolymarketQuotes {
                        market,
                        price_changes: immediate,
                        timestamp,
                    }),
                ))
            }
            MarketWsMessage::TickSizeChange(change) => {
                if frames_received > self.frames_before_write
                    && self.is_buffered_asset(change.asset_id)
                {
                    self.mark_lost();
                }
                Some(PolymarketWsMessage::Market(
                    MarketWsMessage::TickSizeChange(change),
                ))
            }
            other => Some(PolymarketWsMessage::Market(other)),
        }
    }
}

enum LoopEvent {
    SendDone(Option<Result<(), SendError>>),
    Heartbeat(u64),
    Command(HandlerCommand),
    Frame(u64, Message),
    Closed,
}

async fn receive_input(
    cmd_rx: &mut UnboundedReceiver<HandlerCommand>,
    raw_rx: &mut UnboundedReceiver<(u64, Message)>,
    market_heartbeat_next: Option<(tokio::time::Instant, u64)>,
) -> LoopEvent {
    let mut cmd_open = !(cmd_rx.is_closed() && cmd_rx.is_empty());
    let mut raw_open = !(raw_rx.is_closed() && raw_rx.is_empty());

    loop {
        if !cmd_open && !raw_open {
            return LoopEvent::Closed;
        }

        tokio::select! {
            connection_epoch = async move {
                let (deadline, connection_epoch) = market_heartbeat_next.unwrap();
                tokio::time::sleep_until(deadline).await;
                connection_epoch
            }, if market_heartbeat_next.is_some() => return LoopEvent::Heartbeat(connection_epoch),
            cmd = cmd_rx.recv(), if cmd_open => match cmd {
                Some(cmd) => return LoopEvent::Command(cmd),
                None => cmd_open = false,
            },
            raw = raw_rx.recv(), if raw_open => match raw {
                Some((epoch, raw)) => return LoopEvent::Frame(epoch, raw),
                None => raw_open = false,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_util::StreamExt;
    use nautilus_common::testing::wait_until_async;
    use nautilus_network::websocket::{TransportBackend, WebSocketConfig, channel_message_handler};
    use parking_lot::Mutex;
    use rstest::{fixture, rstest};
    use serde_json::{Value, json};

    use super::*;
    use crate::common::enums::PolymarketOrderSide;

    const MARKET_ASSET_ID: &str =
        "71321045679252212594626385532706912750332728571942532289631379312455583992563";

    #[fixture]
    fn market_handler() -> FeedHandler {
        feed_handler(WsChannel::Market).0
    }

    #[fixture]
    fn user_handler() -> FeedHandler {
        feed_handler(WsChannel::User).0
    }

    #[rstest]
    #[tokio::test]
    async fn message_buffer_drains_in_arrival_order() {
        let (mut handler, raw_tx) = feed_handler(WsChannel::Market);
        let book = include_str!("../../test_data/ws_market_book_msg.json");
        let trade = include_str!("../../test_data/ws_market_last_trade_msg.json");
        let price_change = include_str!("../../test_data/ws_market_price_change_msg.json");
        let best_bid_ask = include_str!("../../test_data/ws_market_best_bid_ask_msg.json");
        let batch = format!("[{book},{trade},{price_change}]");

        raw_tx
            .send((0, Message::Text(batch.into())))
            .expect("queue market batch");
        raw_tx
            .send((0, Message::Text(best_bid_ask.into())))
            .expect("queue next market frame");
        raw_tx
            .send((0, Message::Close(None)))
            .expect("queue close frame");

        assert!(matches!(
            handler.next().await,
            Some(PolymarketWsMessage::Market(MarketWsMessage::Book(_)))
        ));
        assert!(matches!(
            handler.next().await,
            Some(PolymarketWsMessage::Market(
                MarketWsMessage::LastTradePrice(_)
            ))
        ));
        assert!(matches!(
            handler.next().await,
            Some(PolymarketWsMessage::Market(MarketWsMessage::PriceChange(_)))
        ));
        assert!(matches!(
            handler.next().await,
            Some(PolymarketWsMessage::Market(MarketWsMessage::BestBidAsk(_)))
        ));
        assert!(handler.next().await.is_none());
    }

    fn feed_handler(channel: WsChannel) -> (FeedHandler, UnboundedSender<(u64, Message)>) {
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();

        let handler = FeedHandler::new(
            Arc::new(AtomicBool::new(false)),
            channel,
            None,
            cmd_rx,
            raw_rx,
            out_tx,
            None,
            SubscriptionState::new(':'),
            Arc::new(AtomicBool::new(false)),
            None,
            AuthTracker::new(),
            false,
            false,
        );

        (handler, raw_tx)
    }

    async fn recording_server() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind recording server");
        let addr = listener.local_addr().expect("recording server address");
        let messages = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::clone(&messages);

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept websocket client");
            let mut socket = tokio_tungstenite::accept_async(stream)
                .await
                .expect("accept websocket handshake");

            while let Some(message) = socket.next().await {
                match message.expect("read websocket message") {
                    Message::Text(text) => received.lock().push(text.to_string()),
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });

        (format!("ws://{addr}"), messages)
    }

    async fn recording_client(url: String) -> WebSocketClient {
        let config = WebSocketConfig::builder()
            .url(url)
            .backend(TransportBackend::Tungstenite)
            .build()
            .expect("valid websocket config");
        let (message_handler, _message_rx) = channel_message_handler();
        WebSocketClient::builder()
            .config(config)
            .message_handler(message_handler)
            .connect()
            .await
            .expect("connect websocket client")
    }

    fn market_handler_with(
        client: WebSocketClient,
    ) -> (
        FeedHandler,
        UnboundedSender<(u64, Message)>,
        SubscriptionState,
    ) {
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
        let subscriptions = SubscriptionState::new(':');

        let handler = FeedHandler::new(
            Arc::new(AtomicBool::new(false)),
            WsChannel::Market,
            Some(client),
            cmd_rx,
            raw_rx,
            out_tx,
            None,
            subscriptions.clone(),
            Arc::new(AtomicBool::new(false)),
            None,
            AuthTracker::new(),
            false,
            false,
        );

        (handler, raw_tx, subscriptions)
    }

    fn market_handler_with_cmd_tx(
        client: WebSocketClient,
    ) -> (
        FeedHandler,
        tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
        UnboundedSender<(u64, Message)>,
        SubscriptionState,
    ) {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
        let subscriptions = SubscriptionState::new(':');

        let handler = FeedHandler::new(
            Arc::new(AtomicBool::new(false)),
            WsChannel::Market,
            Some(client),
            cmd_rx,
            raw_rx,
            out_tx,
            None,
            subscriptions.clone(),
            Arc::new(AtomicBool::new(false)),
            None,
            AuthTracker::new(),
            false,
            false,
        );

        (handler, cmd_tx, raw_tx, subscriptions)
    }

    #[rstest]
    #[tokio::test]
    async fn initial_market_replay_recovers_on_current_connection_epoch() {
        let (url, messages) = recording_server().await;
        let client = recording_client(url).await;

        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();

        let mut handler = FeedHandler::new(
            Arc::new(AtomicBool::new(false)),
            WsChannel::Market,
            Some(client),
            cmd_rx,
            raw_rx,
            out_tx,
            None,
            SubscriptionState::new(':'),
            Arc::new(AtomicBool::new(true)),
            Some((vec![], 1)),
            AuthTracker::new(),
            false,
            true,
        );

        raw_tx
            .send((0, Message::Text(RECONNECTED.into())))
            .expect("queue reconnect notification");

        assert!(matches!(
            handler.next().await,
            Some(PolymarketWsMessage::Reconnected { .. }),
        ));
        flush_pending_sends(&mut handler).await;
        handler
            .client
            .as_ref()
            .expect("websocket client")
            .send_text_on_connection("barrier".to_string(), None, 0)
            .await
            .expect("send barrier on current connection");

        wait_until_async(
            || {
                let messages = Arc::clone(&messages);
                async move { messages.lock().len() >= 2 }
            },
            Duration::from_secs(1),
        )
        .await;

        {
            let messages = messages.lock();
            assert_eq!(messages.len(), 2);
            assert_eq!(
                serde_json::from_str::<Value>(&messages[0]).expect("valid subscribe payload"),
                json!({
                    "assets_ids": [],
                    "type": "market",
                    "initial_dump": true,
                    "custom_feature_enabled": true,
                }),
            );
            assert_eq!(messages[1], "barrier");
        }

        handler
            .client
            .as_ref()
            .expect("websocket client")
            .disconnect()
            .await;
    }

    #[rstest]
    #[tokio::test]
    async fn market_text_heartbeat_follows_initial_subscription() {
        let (url, messages) = recording_server().await;
        let client = recording_client(url).await;
        let connection_epoch = client.connection_epoch();
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();

        let mut handler = FeedHandler::new(
            Arc::new(AtomicBool::new(false)),
            WsChannel::Market,
            Some(client),
            cmd_rx,
            raw_rx,
            out_tx,
            None,
            SubscriptionState::new(':'),
            Arc::new(AtomicBool::new(false)),
            None,
            AuthTracker::new(),
            false,
            false,
        );

        handler.queue_subscribe_market(vec![MARKET_ASSET_ID.to_string()], None);
        flush_pending_sends(&mut handler).await;
        wait_for_recorded_messages(&messages, 1).await;

        tokio::time::pause();

        let task = tokio::spawn(async move {
            let message = handler.next().await;
            (handler, message)
        });

        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(POLYMARKET_HEARTBEAT_SECS)).await;
        wait_for_recorded_messages(&messages, 2).await;

        raw_tx
            .send((connection_epoch, Message::Text(RECONNECTED.into())))
            .expect("queue reconnect notification");
        let (mut handler, message) = task.await.expect("join handler task");
        assert!(matches!(
            message,
            Some(PolymarketWsMessage::Reconnected { .. })
        ));
        flush_pending_sends(&mut handler).await;
        wait_for_recorded_messages(&messages, 3).await;

        let task = tokio::spawn(async move {
            let message = handler.next().await;
            (handler, message)
        });

        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(POLYMARKET_HEARTBEAT_SECS)).await;
        wait_for_recorded_messages(&messages, 4).await;

        cmd_tx
            .send(HandlerCommand::Disconnect)
            .expect("queue disconnect");
        let (_, message) = task.await.expect("join handler task");
        assert!(message.is_none());

        let messages = messages.lock().clone();
        let expected_subscription = json!({
            "assets_ids": [MARKET_ASSET_ID],
            "type": "market",
            "initial_dump": true,
        });
        assert_eq!(messages.len(), 4);
        assert_eq!(
            serde_json::from_str::<Value>(&messages[0]).expect("valid subscribe payload"),
            expected_subscription,
        );
        assert_eq!(messages[1], POLYMARKET_HEARTBEAT_PAYLOAD);
        assert_eq!(
            serde_json::from_str::<Value>(&messages[2]).expect("valid replay payload"),
            expected_subscription,
        );
        assert_eq!(messages[3], POLYMARKET_HEARTBEAT_PAYLOAD);
    }

    #[rstest]
    #[tokio::test]
    async fn incremental_market_subscription_preserves_heartbeat_deadline() {
        let (url, messages) = recording_server().await;
        let client = recording_client(url).await;
        let connection_epoch = client.connection_epoch();
        let (mut handler, _raw_tx, _) = market_handler_with(client);

        tokio::time::pause();
        handler.queue_subscribe_market(vec![MARKET_ASSET_ID.to_string()], None);
        flush_pending_sends(&mut handler).await;
        let heartbeat_next = Some((
            tokio::time::Instant::now() + Duration::from_secs(POLYMARKET_HEARTBEAT_SECS),
            connection_epoch,
        ));
        assert_eq!(handler.market_heartbeat_next, heartbeat_next);

        tokio::time::advance(Duration::from_secs(POLYMARKET_HEARTBEAT_SECS / 2)).await;
        handler.queue_subscribe_market(vec!["second-asset".to_string()], None);
        flush_pending_sends(&mut handler).await;
        wait_for_recorded_messages(&messages, 2).await;

        let messages = messages.lock().clone();
        assert_eq!(handler.market_heartbeat_next, heartbeat_next);
        assert_eq!(messages.len(), 2);
        assert_eq!(
            serde_json::from_str::<Value>(&messages[0]).expect("valid initial payload"),
            json!({
                "assets_ids": [MARKET_ASSET_ID],
                "type": "market",
                "initial_dump": true,
            }),
        );
        assert_eq!(
            serde_json::from_str::<Value>(&messages[1]).expect("valid incremental payload"),
            json!({
                "assets_ids": ["second-asset"],
                "operation": "subscribe",
                "initial_dump": true,
            }),
        );
    }

    #[rstest]
    #[tokio::test]
    async fn market_heartbeat_stays_bound_to_subscribed_connection() {
        let (url, messages) = recording_server().await;
        let client = recording_client(url).await;
        let connection_epoch = client.connection_epoch();
        let connection_epoch_atomic = client.connection_epoch_atomic();
        let (mut handler, raw_tx, _) = market_handler_with(client);

        handler.queue_subscribe_market(vec![MARKET_ASSET_ID.to_string()], None);
        flush_pending_sends(&mut handler).await;
        wait_for_recorded_messages(&messages, 1).await;

        let replacement_epoch = connection_epoch + 1;
        connection_epoch_atomic.store(replacement_epoch, Ordering::Release);
        handler
            .pending_sends
            .push_back(PendingSend::write(WriteKind::Heartbeat(connection_epoch)));
        flush_pending_sends(&mut handler).await;
        raw_tx
            .send((replacement_epoch, Message::Text(RECONNECTED.into())))
            .expect("queue reconnect notification");

        assert!(matches!(
            handler.next().await,
            Some(PolymarketWsMessage::Reconnected { .. }),
        ));
        flush_pending_sends(&mut handler).await;
        handler
            .client
            .as_ref()
            .expect("websocket client")
            .send_text_on_connection("barrier".to_string(), None, replacement_epoch)
            .await
            .expect("send barrier on replacement connection");
        wait_until_async(
            || {
                let messages = Arc::clone(&messages);
                async move {
                    messages
                        .lock()
                        .last()
                        .is_some_and(|message| message == "barrier")
                }
            },
            Duration::from_secs(1),
        )
        .await;

        let messages = messages.lock().clone();
        let expected_subscription = json!({
            "assets_ids": [MARKET_ASSET_ID],
            "type": "market",
            "initial_dump": true,
        });
        assert_eq!(messages.len(), 3);
        assert_eq!(
            serde_json::from_str::<Value>(&messages[0]).expect("valid subscribe payload"),
            expected_subscription,
        );
        assert_eq!(
            serde_json::from_str::<Value>(&messages[1]).expect("valid replay payload"),
            expected_subscription,
        );
        assert_eq!(messages[2], "barrier");

        handler
            .client
            .as_ref()
            .expect("websocket client")
            .disconnect()
            .await;
    }

    async fn wait_for_recorded_messages(messages: &Arc<Mutex<Vec<String>>>, expected: usize) {
        wait_until_async(
            || {
                let messages = Arc::clone(messages);
                async move { messages.lock().len() == expected }
            },
            Duration::from_secs(1),
        )
        .await;
    }

    #[rstest]
    #[case(include_str!("../../test_data/ws_market_book_msg.json"))]
    #[case(include_str!("../../test_data/ws_market_last_trade_msg.json"))]
    #[tokio::test]
    async fn market_subscription_confirms_from_first_book_or_trade(#[case] payload: &str) {
        let (url, messages) = recording_server().await;
        let client = recording_client(url).await;
        let (mut handler, raw_tx, subscriptions) = market_handler_with(client);

        handler.queue_subscribe_market(vec![MARKET_ASSET_ID.to_string()], None);
        flush_pending_sends(&mut handler).await;
        wait_until_async(
            || {
                let messages = Arc::clone(&messages);
                async move { !messages.lock().is_empty() }
            },
            Duration::from_secs(1),
        )
        .await;

        assert_eq!(
            subscriptions.pending_subscribe_topics(),
            vec![MARKET_ASSET_ID]
        );
        assert_eq!(subscriptions.len(), 0);

        raw_tx
            .send((0, Message::Text(payload.into())))
            .expect("queue market data");
        assert!(matches!(
            handler.next().await,
            Some(PolymarketWsMessage::Market(_)),
        ));

        assert!(subscriptions.pending_subscribe_topics().is_empty());
        assert_eq!(subscriptions.len(), 1);

        handler
            .client
            .as_ref()
            .expect("websocket client")
            .disconnect()
            .await;
    }

    #[rstest]
    fn unsolicited_market_data_does_not_create_subscription(mut market_handler: FeedHandler) {
        let (messages, _) =
            market_handler.parse_messages(include_str!("../../test_data/ws_market_book_msg.json"));

        market_handler.confirm_market_subscriptions(0, &messages);

        assert!(market_handler.subscriptions.is_empty());
    }

    #[rstest]
    fn market_batch_confirms_trade_but_not_price_change(mut market_handler: FeedHandler) {
        let price_change_asset_id = "101";
        let trade_asset_id = "202";
        market_handler
            .subscriptions
            .mark_subscribe(price_change_asset_id);
        market_handler.subscriptions.mark_subscribe(trade_asset_id);
        market_handler
            .market_subscription_epochs
            .insert(price_change_asset_id.to_string(), 0);
        market_handler
            .market_subscription_epochs
            .insert(trade_asset_id.to_string(), 0);
        let (messages, _) = market_handler.parse_messages(include_str!(
            "../../test_data/ws_market_mixed_known_unknown.json"
        ));

        market_handler.confirm_market_subscriptions(0, &messages);

        assert_eq!(
            market_handler.subscriptions.pending_subscribe_topics(),
            vec![price_change_asset_id]
        );
        assert_eq!(market_handler.subscriptions.len(), 1);
    }

    #[rstest]
    fn market_subscription_confirmation_requires_sent_current_epoch(
        mut market_handler: FeedHandler,
    ) {
        market_handler.subscriptions.mark_subscribe(MARKET_ASSET_ID);
        let (messages, _) =
            market_handler.parse_messages(include_str!("../../test_data/ws_market_book_msg.json"));

        market_handler.confirm_market_subscriptions(0, &messages);
        assert_eq!(
            market_handler.subscriptions.pending_subscribe_topics(),
            vec![MARKET_ASSET_ID]
        );
        assert_eq!(market_handler.subscriptions.len(), 0);

        market_handler
            .market_subscription_epochs
            .insert(MARKET_ASSET_ID.to_string(), 1);
        market_handler.confirm_market_subscriptions(0, &messages);
        assert_eq!(
            market_handler.subscriptions.pending_subscribe_topics(),
            vec![MARKET_ASSET_ID]
        );
        assert_eq!(market_handler.subscriptions.len(), 0);

        market_handler.confirm_market_subscriptions(1, &messages);
        assert!(
            market_handler
                .subscriptions
                .pending_subscribe_topics()
                .is_empty()
        );
        assert_eq!(market_handler.subscriptions.len(), 1);
    }

    #[rstest]
    #[tokio::test]
    async fn reconnect_replay_requires_current_connection_data() {
        let cancelled_asset_id = "cancelled-asset";
        let (url, _) = recording_server().await;
        let client = recording_client(url).await;
        let connection_epoch = client.connection_epoch();
        let (mut handler, raw_tx, subscriptions) = market_handler_with(client);
        subscriptions.mark_subscribe(MARKET_ASSET_ID);
        subscriptions.confirm_subscribe(MARKET_ASSET_ID);
        subscriptions.mark_subscribe(cancelled_asset_id);
        subscriptions.confirm_subscribe(cancelled_asset_id);
        subscriptions.mark_unsubscribe(cancelled_asset_id);

        handler.resubscribe_all(connection_epoch);
        flush_pending_sends(&mut handler).await;

        assert_eq!(
            subscriptions.pending_subscribe_topics(),
            vec![MARKET_ASSET_ID]
        );
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert_eq!(subscriptions.len(), 0);

        raw_tx
            .send((
                connection_epoch,
                Message::Text(include_str!("../../test_data/ws_market_book_msg.json").into()),
            ))
            .expect("queue market data");
        assert!(matches!(
            handler.next().await,
            Some(PolymarketWsMessage::Market(_)),
        ));

        assert!(subscriptions.pending_subscribe_topics().is_empty());
        assert_eq!(subscriptions.len(), 1);

        handler
            .client
            .as_ref()
            .expect("websocket client")
            .disconnect()
            .await;
    }

    #[rstest]
    #[tokio::test]
    async fn failed_market_subscribe_stays_pending_for_reconnect_replay() {
        let (url, _) = recording_server().await;
        let client = recording_client(url).await;
        client.disconnect().await;
        let (mut handler, raw_tx, subscriptions) = market_handler_with(client);
        subscriptions.mark_subscribe(MARKET_ASSET_ID);
        subscriptions.confirm_subscribe(MARKET_ASSET_ID);

        assert!(subscriptions.pending_subscribe_topics().is_empty());
        assert_eq!(subscriptions.len(), 1);

        handler.queue_subscribe_market(vec![MARKET_ASSET_ID.to_string()], None);
        flush_pending_sends(&mut handler).await;

        assert_eq!(
            subscriptions.pending_subscribe_topics(),
            vec![MARKET_ASSET_ID]
        );
        assert_eq!(subscriptions.len(), 0);

        raw_tx
            .send((
                0,
                Message::Text(include_str!("../../test_data/ws_market_book_msg.json").into()),
            ))
            .expect("queue stale market data");
        assert!(matches!(
            handler.next().await,
            Some(PolymarketWsMessage::Market(_)),
        ));
        assert_eq!(
            subscriptions.pending_subscribe_topics(),
            vec![MARKET_ASSET_ID]
        );
        assert_eq!(subscriptions.len(), 0);

        let (replay_url, messages) = recording_server().await;
        let replay_client = recording_client(replay_url).await;
        let connection_epoch = replay_client.connection_epoch();
        handler.client = Some(Arc::new(replay_client));
        handler.resubscribe_all(connection_epoch);
        flush_pending_sends(&mut handler).await;
        wait_until_async(
            || {
                let messages = Arc::clone(&messages);
                async move { !messages.lock().is_empty() }
            },
            Duration::from_secs(1),
        )
        .await;

        {
            let messages = messages.lock();
            assert_eq!(messages.len(), 1);
            assert_eq!(
                serde_json::from_str::<Value>(&messages[0]).expect("valid subscribe payload"),
                json!({
                    "assets_ids": [MARKET_ASSET_ID],
                    "type": "market",
                    "initial_dump": true,
                }),
            );
        }

        assert_eq!(
            subscriptions.pending_subscribe_topics(),
            vec![MARKET_ASSET_ID]
        );
        assert_eq!(subscriptions.len(), 0);

        handler
            .client
            .as_ref()
            .expect("websocket client")
            .disconnect()
            .await;
    }

    #[rstest]
    fn test_parse_market_batch_skips_unknown_event(market_handler: FeedHandler) {
        let (messages, had_error) = market_handler.parse_messages(include_str!(
            "../../test_data/ws_market_mixed_known_unknown.json"
        ));
        assert!(had_error);

        assert_eq!(messages.len(), 2);

        let PolymarketWsMessage::Market(MarketWsMessage::PriceChange(quotes)) = &messages[0] else {
            panic!("Expected first message to be a price change");
        };

        assert_eq!(
            quotes.market,
            "0x1111111111111111111111111111111111111111111111111111111111111111"
        );
        assert_eq!(quotes.timestamp, "1700000000001");
        assert_eq!(quotes.price_changes.len(), 1);

        let quote = &quotes.price_changes[0];
        assert_eq!(quote.asset_id, "101");
        assert_eq!(quote.price, "0.37");
        assert_eq!(quote.side, PolymarketOrderSide::Buy);
        assert_eq!(quote.size, "12.5");
        assert_eq!(quote.hash, "price-change-hash");
        assert_eq!(quote.best_bid.as_deref(), Some("0.36"));
        assert_eq!(quote.best_ask.as_deref(), Some("0.38"));

        let PolymarketWsMessage::Market(MarketWsMessage::LastTradePrice(trade)) = &messages[1]
        else {
            panic!("Expected second message to be a last trade price");
        };

        assert_eq!(
            trade.market,
            "0x2222222222222222222222222222222222222222222222222222222222222222"
        );
        assert_eq!(trade.asset_id, "202");
        assert_eq!(trade.fee_rate_bps, "17");
        assert_eq!(trade.price, "0.63");
        assert_eq!(trade.side, PolymarketOrderSide::Sell);
        assert_eq!(trade.size, "4.25");
        assert_eq!(trade.timestamp, "1700000000003");
        assert_eq!(trade.transaction_hash.as_deref(), Some("0xtrade-hash"));
    }

    #[rstest]
    fn test_parse_market_single_message(market_handler: FeedHandler) {
        let (messages, had_error) = market_handler.parse_messages(include_str!(
            "../../test_data/ws_market_last_trade_msg.json"
        ));
        assert!(!had_error);

        assert_eq!(messages.len(), 1);

        let PolymarketWsMessage::Market(MarketWsMessage::LastTradePrice(trade)) = &messages[0]
        else {
            panic!("Expected a last trade price");
        };

        assert_eq!(
            trade.market,
            "0xdd22472e552920b8438158ea7238bfadfa4f736aa4cee91a6b86c39ead110917"
        );
        assert_eq!(
            trade.asset_id,
            "71321045679252212594626385532706912750332728571942532289631379312455583992563"
        );
        assert_eq!(trade.fee_rate_bps, "0");
        assert_eq!(trade.price, "0.51");
        assert_eq!(trade.side, PolymarketOrderSide::Buy);
        assert_eq!(trade.size, "25.0");
        assert_eq!(trade.timestamp, "1703875202000");
        assert!(trade.transaction_hash.is_none());
    }

    #[rstest]
    fn test_parse_user_batch(user_handler: FeedHandler) {
        let (messages, had_error) =
            user_handler.parse_messages(include_str!("../../test_data/ws_user_batch_msg.json"));
        assert!(!had_error);

        let actual: Vec<UserWsMessage> = messages
            .into_iter()
            .map(|message| match message {
                PolymarketWsMessage::User(message) => message,
                other => panic!("Expected user message, received {other:?}"),
            })
            .collect();

        let expected: Vec<UserWsMessage> =
            serde_json::from_str(include_str!("../../test_data/ws_user_batch_msg.json"))
                .expect("user batch fixture should deserialize");

        assert_eq!(actual, expected);
    }

    fn cycle_asset_ids() -> Vec<String> {
        vec![MARKET_ASSET_ID.to_string()]
    }

    fn assert_desired(handler: &FeedHandler, subscriptions: &SubscriptionState) {
        assert!(
            handler.market_subscription_desired(MARKET_ASSET_ID),
            "cycle must preserve desired ownership"
        );
        assert!(
            subscriptions.pending_unsubscribe_topics().is_empty(),
            "cycle must never mark desired assets for unsubscribe"
        );
    }

    /// Classifies client frames: `subscribe` covers both the initial
    /// `type: market` frame and later `operation` frames.
    fn frame_kind(frame: &str) -> &str {
        let value: Value = serde_json::from_str(frame).expect("client frame should be JSON");
        if value.get("operation").and_then(Value::as_str) == Some("unsubscribe") {
            return "unsubscribe";
        }

        if value.get("operation").and_then(Value::as_str) == Some("subscribe")
            || value.get("type").and_then(Value::as_str) == Some("market")
        {
            return "subscribe";
        }

        panic!("unexpected client frame: {frame}");
    }

    fn frame_assets(frame: &str) -> Vec<String> {
        let value: Value = serde_json::from_str(frame).expect("client frame should be JSON");
        value
            .get("assets_ids")
            .and_then(Value::as_array)
            .expect("frame should carry assets_ids")
            .iter()
            .map(|id| {
                id.as_str()
                    .expect("asset id should be a string")
                    .to_string()
            })
            .collect()
    }

    #[rstest]
    #[tokio::test]
    async fn cycle_market_subscription_resubscribes_without_changing_desired_state() {
        let (url, messages) = recording_server().await;
        let client = recording_client(url).await;
        let (mut handler, _raw_tx, subscriptions) = market_handler_with(client);
        subscriptions.mark_subscribe(MARKET_ASSET_ID);

        let gate = SnapshotGate::default();
        gate.lock().close();

        let outcome = run_cycle(
            &mut handler,
            cycle_asset_ids(),
            CancellationToken::new(),
            gate.clone(),
        )
        .await;
        assert!(matches!(outcome, CycleMarketOutcome::Completed));
        assert!(!gate.lock().is_closed());

        wait_for_recorded_messages(&messages, 2).await;
        let frames = messages.lock().clone();
        assert_eq!(frame_kind(&frames[0]), "unsubscribe");
        assert_eq!(frame_kind(&frames[1]), "subscribe");

        for frame in &frames {
            assert_eq!(frame_assets(frame), cycle_asset_ids());
        }

        assert_desired(&handler, &subscriptions);

        handler
            .client
            .as_ref()
            .expect("websocket client")
            .disconnect()
            .await;
    }

    #[rstest]
    #[tokio::test]
    async fn cycle_market_subscription_precancelled_sends_nothing() {
        let (url, messages) = recording_server().await;
        let client = recording_client(url).await;
        let (mut handler, _raw_tx, subscriptions) = market_handler_with(client);
        subscriptions.mark_subscribe(MARKET_ASSET_ID);

        let cancel = CancellationToken::new();
        cancel.cancel();
        let outcome = run_cycle(
            &mut handler,
            cycle_asset_ids(),
            cancel,
            SnapshotGate::default(),
        )
        .await;
        assert!(matches!(outcome, CycleMarketOutcome::Cancelled));

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(messages.lock().is_empty());
        assert_desired(&handler, &subscriptions);

        handler
            .client
            .as_ref()
            .expect("websocket client")
            .disconnect()
            .await;
    }

    #[rstest]
    #[tokio::test]
    async fn cycle_market_subscription_without_client_fails_closed(
        mut market_handler: FeedHandler,
    ) {
        let subscriptions = market_handler.subscriptions.clone();
        subscriptions.mark_subscribe(MARKET_ASSET_ID);
        let outcome = run_cycle(
            &mut market_handler,
            cycle_asset_ids(),
            CancellationToken::new(),
            SnapshotGate::default(),
        )
        .await;
        assert!(matches!(
            outcome,
            CycleMarketOutcome::SendFailed(SendError::Closed)
        ));
        assert_desired(&market_handler, &subscriptions);
    }

    #[rstest]
    #[tokio::test]
    async fn cycle_market_subscription_rejects_undesired_asset() {
        let (url, messages) = recording_server().await;
        let client = recording_client(url).await;
        let (mut handler, _raw_tx, _subscriptions) = market_handler_with(client);

        let outcome = run_cycle(
            &mut handler,
            cycle_asset_ids(),
            CancellationToken::new(),
            SnapshotGate::default(),
        )
        .await;
        assert!(matches!(outcome, CycleMarketOutcome::NotDesired));

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(messages.lock().is_empty());

        handler
            .client
            .as_ref()
            .expect("websocket client")
            .disconnect()
            .await;
    }

    #[rstest]
    #[tokio::test]
    async fn cycle_market_subscription_after_disconnect_fails_send() {
        let (url, messages) = recording_server().await;
        let client = recording_client(url).await;
        let (mut handler, _raw_tx, subscriptions) = market_handler_with(client);
        subscriptions.mark_subscribe(MARKET_ASSET_ID);

        handler
            .client
            .as_ref()
            .expect("websocket client")
            .disconnect()
            .await;

        let outcome = run_cycle(
            &mut handler,
            cycle_asset_ids(),
            CancellationToken::new(),
            SnapshotGate::default(),
        )
        .await;
        assert!(matches!(
            outcome,
            CycleMarketOutcome::SendFailed(SendError::Closed)
        ));

        // Leg 1 never wrote, so desired state is retained for retry/replay
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(messages.lock().is_empty());
        assert_desired(&handler, &subscriptions);
    }

    #[rstest]
    #[tokio::test]
    async fn cycle_followed_by_queued_unsubscribe_honors_the_unsubscribe() {
        let (url, messages) = recording_server().await;
        let client = recording_client(url).await;
        let (mut handler, cmd_tx, _raw_tx, subscriptions) = market_handler_with_cmd_tx(client);
        subscriptions.mark_subscribe(MARKET_ASSET_ID);

        let (responder, response) = tokio::sync::oneshot::channel();
        cmd_tx
            .send(HandlerCommand::CycleMarketSubscription {
                asset_ids: cycle_asset_ids(),
                cancel: CancellationToken::new(),
                responder,
                gate: SnapshotGate::default(),
            })
            .expect("queue cycle command");

        cmd_tx
            .send(HandlerCommand::UnsubscribeMarket(cycle_asset_ids()))
            .expect("queue unsubscribe command");

        tokio::pin!(response);

        let outcome = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    biased;
                    result = &mut response => return result.expect("cycle responder open"),
                    _ = handler.next() => {}
                }
            }
        })
        .await
        .expect("cycle should respond");

        assert!(matches!(
            outcome,
            CycleMarketOutcome::Completed | CycleMarketOutcome::NotDesired
        ));

        tokio::time::timeout(Duration::from_secs(5), async {
            while handler.market_subscription_desired(MARKET_ASSET_ID)
                || !handler.pending_sends.is_empty()
            {
                tokio::select! {
                    _ = handler.next() => {}
                    () = tokio::time::sleep(Duration::from_millis(10)) => {}
                }
            }
        })
        .await
        .expect("queued unsubscribe should complete");

        let epoch = handler.current_epoch().expect("client epoch");
        handler
            .client
            .as_ref()
            .expect("websocket client")
            .send_text_on_connection("barrier".to_string(), None, epoch)
            .await
            .expect("send barrier");
        wait_until_async(
            || {
                let messages = Arc::clone(&messages);
                async move { messages.lock().last().is_some_and(|msg| msg == "barrier") }
            },
            Duration::from_secs(1),
        )
        .await;

        let recorded = messages.lock().clone();
        let frames: Vec<&str> = recorded
            .iter()
            .filter(|frame| frame.as_str() != "barrier")
            .map(|frame| frame_kind(frame))
            .collect();

        if matches!(outcome, CycleMarketOutcome::Completed) {
            assert_eq!(frames, ["unsubscribe", "subscribe", "unsubscribe"]);
        } else {
            assert!(
                matches!(
                    frames.as_slice(),
                    ["unsubscribe"]
                        | ["unsubscribe", "unsubscribe"]
                        | ["unsubscribe", "subscribe", "unsubscribe"]
                ),
                "unexpected wire frames for NotDesired cycle: {frames:?}",
            );
        }

        assert!(!handler.market_subscription_desired(MARKET_ASSET_ID));

        handler
            .client
            .as_ref()
            .expect("websocket client")
            .disconnect()
            .await;
    }

    async fn flush_pending_sends(handler: &mut FeedHandler) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !handler.pending_sends.is_empty() {
                handler.prepare_front_pending_send();
                let Some(pending) = handler.pending_sends.front_mut() else {
                    break;
                };
                let outcome = pending.poll_outcome().await;
                handler.advance_pending_send(outcome);
            }
        })
        .await
        .expect("pending sends should flush");
    }

    async fn run_cycle(
        handler: &mut FeedHandler,
        asset_ids: Vec<String>,
        cancel: CancellationToken,
        gate: SnapshotGate,
    ) -> CycleMarketOutcome {
        let (responder, response) = tokio::sync::oneshot::channel();
        handler
            .pending_sends
            .push_back(PendingSend::Cycle(Box::new(PendingCycle {
                asset_ids,
                cancel,
                responder,
                gate,
                stage: CycleStage::Queued,
            })));
        flush_pending_sends(handler).await;
        response.await.expect("cycle responder open")
    }

    async fn test_market_feed() -> (
        FeedHandler,
        tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
        UnboundedSender<(u64, Message)>,
        SubscriptionState,
        Arc<Mutex<Vec<String>>>,
    ) {
        let (url, messages) = recording_server().await;
        let client = recording_client(url).await;
        let (handler, cmd_tx, raw_tx, subscriptions) = market_handler_with_cmd_tx(client);
        (handler, cmd_tx, raw_tx, subscriptions, messages)
    }

    fn send_text(raw_tx: &UnboundedSender<(u64, Message)>, epoch: u64, payload: String) {
        raw_tx.send((epoch, Message::Text(payload.into()))).unwrap();
    }

    fn book_json(asset_id: &str, timestamp: &str, bid_price: &str) -> String {
        json!({
            "event_type": "book",
            "market": "0xdd22472e552920b8438158ea7238bfadfa4f736aa4cee91a6b86c39ead110917",
            "asset_id": asset_id,
            "bids": [{"price": bid_price, "size": "100.0"}],
            "asks": [{"price": "0.55", "size": "100.0"}],
            "timestamp": timestamp,
        })
        .to_string()
    }

    fn price_change_json(timestamp: &str, entries: &[(&str, &str)]) -> String {
        let price_changes: Vec<Value> = entries
            .iter()
            .map(|(asset_id, price)| {
                json!({
                    "asset_id": asset_id,
                    "price": price,
                    "side": "BUY",
                    "size": "10.0",
                    "hash": "0xhash",
                    "best_bid": price,
                    "best_ask": "0.55",
                })
            })
            .collect();
        json!({
            "event_type": "price_change",
            "market": "0xdd22472e552920b8438158ea7238bfadfa4f736aa4cee91a6b86c39ead110917",
            "price_changes": price_changes,
            "timestamp": timestamp,
        })
        .to_string()
    }

    async fn next_msg(handler: &mut FeedHandler) -> PolymarketWsMessage {
        tokio::time::timeout(Duration::from_secs(5), handler.next())
            .await
            .unwrap()
            .unwrap()
    }

    async fn assert_next_pending(handler: &mut FeedHandler) {
        assert!(futures_util::poll!(Box::pin(handler.next())).is_pending());
    }

    fn queue_cycle_cmd(
        cmd_tx: &tokio::sync::mpsc::UnboundedSender<HandlerCommand>,
        asset_ids: Vec<String>,
    ) -> (
        CancellationToken,
        SnapshotGate,
        tokio::sync::oneshot::Receiver<CycleMarketOutcome>,
    ) {
        let cancel = CancellationToken::new();
        let gate = SnapshotGate::default();
        gate.lock().close();
        let (responder, response) = tokio::sync::oneshot::channel();
        cmd_tx
            .send(HandlerCommand::CycleMarketSubscription {
                asset_ids,
                cancel: cancel.clone(),
                responder,
                gate: gate.clone(),
            })
            .unwrap();
        (cancel, gate, response)
    }

    fn stall_front_write(
        handler: &mut FeedHandler,
    ) -> tokio::sync::oneshot::Sender<Result<(), SendError>> {
        handler.prepare_front_pending_send();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let Some(PendingSend::Write(PendingWrite {
            send: Some(send), ..
        })) = handler.pending_sends.front_mut()
        else {
            panic!("expected sending write at queue front");
        };
        *send = Box::pin(async move { rx.await.unwrap() });
        tx
    }

    struct StalledCycle {
        receipt: tokio::sync::oneshot::Sender<Result<(), SendError>>,
        response: tokio::sync::oneshot::Receiver<CycleMarketOutcome>,
        cancel: CancellationToken,
        gate: SnapshotGate,
    }

    async fn stall_cycle(
        handler: &mut FeedHandler,
        asset_ids: Vec<String>,
        leg2: bool,
    ) -> StalledCycle {
        let cancel = CancellationToken::new();
        let gate = SnapshotGate::default();
        gate.lock().close();
        let (responder, response) = tokio::sync::oneshot::channel();
        handler
            .pending_sends
            .push_back(PendingSend::Cycle(Box::new(PendingCycle {
                asset_ids,
                cancel: cancel.clone(),
                responder,
                gate: gate.clone(),
                stage: CycleStage::Queued,
            })));
        handler.prepare_front_pending_send();

        if leg2 {
            let outcome = handler
                .pending_sends
                .front_mut()
                .unwrap()
                .poll_outcome()
                .await;
            handler.advance_pending_send(outcome);
        }

        let (receipt, rx) = tokio::sync::oneshot::channel();
        let Some(PendingSend::Cycle(cycle)) = handler.pending_sends.front_mut() else {
            panic!("expected cycle at queue front");
        };
        let stalled: WriteFuture = Box::pin(async move { rx.await.unwrap() });

        match &mut cycle.stage {
            CycleStage::Leg1 { send, .. } if !leg2 => *send = stalled,
            CycleStage::Leg2 { send, .. } if leg2 => *send = stalled,
            _ => panic!("unexpected cycle stage"),
        }

        StalledCycle {
            receipt,
            response,
            cancel,
            gate,
        }
    }

    async fn drive_until_response(
        handler: &mut FeedHandler,
        response: tokio::sync::oneshot::Receiver<CycleMarketOutcome>,
    ) -> CycleMarketOutcome {
        tokio::pin!(response);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    biased;
                    result = &mut response => return result.expect("cycle responder open"),
                    _ = handler.next() => {}
                }
            }
        })
        .await
        .expect("cycle should resolve")
    }

    #[rstest]
    #[tokio::test]
    async fn pending_write_does_not_block_commands_or_inbound_frames() {
        let (mut handler, cmd_tx, raw_tx, _, messages) = test_market_feed().await;

        handler.queue_subscribe_market(vec![MARKET_ASSET_ID.to_string()], None);
        let first_receipt = stall_front_write(&mut handler);

        cmd_tx
            .send(HandlerCommand::SubscribeMarket(vec!["second".to_string()]))
            .unwrap();
        send_text(
            &raw_tx,
            0,
            include_str!("../../test_data/ws_market_last_trade_msg.json").to_string(),
        );

        assert!(matches!(
            next_msg(&mut handler).await,
            PolymarketWsMessage::Market(MarketWsMessage::LastTradePrice(_))
        ));
        assert_next_pending(&mut handler).await;
        assert_eq!(handler.pending_sends.len(), 2);

        first_receipt.send(Ok(())).unwrap();
        flush_pending_sends(&mut handler).await;
        wait_for_recorded_messages(&messages, 1).await;
        assert_eq!(
            serde_json::from_str::<Value>(&messages.lock()[0]).unwrap(),
            json!({"assets_ids": ["second"], "operation": "subscribe", "initial_dump": true}),
        );

        handler.client.as_ref().unwrap().disconnect().await;
    }

    #[rstest]
    #[tokio::test]
    async fn early_snapshot_buffers_post_write_prefix_and_keeps_unrelated_assets_flowing() {
        let (mut handler, _, raw_tx, subscriptions, _) = test_market_feed().await;
        let epoch = handler.current_epoch().unwrap();
        subscriptions.mark_subscribe(MARKET_ASSET_ID);

        // Pre-write snapshot queued before Leg 2 starts must not be buffered as fresh
        send_text(&raw_tx, epoch, book_json(MARKET_ASSET_ID, "1000", "0.40"));

        let mut cycle = stall_cycle(&mut handler, cycle_asset_ids(), true).await;
        send_text(&raw_tx, epoch, book_json(MARKET_ASSET_ID, "2000", "0.50"));
        send_text(
            &raw_tx,
            epoch,
            price_change_json("2001", &[(MARKET_ASSET_ID, "0.51"), ("other", "0.33")]),
        );

        // Unrelated asset flows immediately while gate stays closed
        assert!(matches!(
            next_msg(&mut handler).await,
            PolymarketWsMessage::Market(MarketWsMessage::PriceChange(quotes))
                if quotes.price_changes.len() == 1 && quotes.price_changes[0].asset_id == "other"
        ));
        assert!(cycle.gate.lock().is_closed());
        assert!(cycle.response.try_recv().is_err());

        // Queue one more update before resolving Leg 2 to exercise Draining before gate open
        send_text(
            &raw_tx,
            epoch,
            price_change_json("2002", &[(MARKET_ASSET_ID, "0.52")]),
        );
        cycle.receipt.send(Ok(())).unwrap();

        let first = next_msg(&mut handler).await;
        assert!(!cycle.gate.lock().is_closed());
        assert!(matches!(
            cycle.response.await.unwrap(),
            CycleMarketOutcome::Completed
        ));
        assert!(subscriptions.pending_subscribe_topics().is_empty());
        assert_eq!(subscriptions.len(), 1);
        assert!(matches!(
            first,
            PolymarketWsMessage::Market(MarketWsMessage::Book(book))
                if book.timestamp == "2000" && book.bids[0].price == "0.50"
        ));
        assert!(matches!(
            next_msg(&mut handler).await,
            PolymarketWsMessage::Market(MarketWsMessage::PriceChange(q))
                if q.timestamp == "2001"
                    && q.price_changes.len() == 1
                    && q.price_changes[0].asset_id == MARKET_ASSET_ID
        ));
        assert!(matches!(
            next_msg(&mut handler).await,
            PolymarketWsMessage::Market(MarketWsMessage::PriceChange(q)) if q.timestamp == "2002"
        ));

        assert_next_pending(&mut handler).await;
        handler.client.as_ref().unwrap().disconnect().await;
    }

    #[rstest]
    #[tokio::test]
    async fn pre_write_snapshot_drains_without_being_buffered_as_fresh() {
        let (mut handler, _, raw_tx, subscriptions, _) = test_market_feed().await;
        let epoch = handler.current_epoch().unwrap();
        subscriptions.mark_subscribe(MARKET_ASSET_ID);

        send_text(&raw_tx, epoch, book_json(MARKET_ASSET_ID, "1000", "0.40"));
        let cycle = stall_cycle(&mut handler, cycle_asset_ids(), true).await;
        cycle.receipt.send(Ok(())).unwrap();

        assert!(matches!(
            drive_until_response(&mut handler, cycle.response).await,
            CycleMarketOutcome::Completed
        ));
        assert!(!cycle.gate.lock().is_closed());
        assert_next_pending(&mut handler).await;
        assert_eq!(
            subscriptions.pending_subscribe_topics(),
            vec![MARKET_ASSET_ID]
        );

        handler.client.as_ref().unwrap().disconnect().await;
    }

    #[derive(Clone, Copy)]
    enum EarlyFailure {
        Overflow,
        SecondBook,
        TickSizeChange,
        ParseError,
    }

    #[rstest]
    #[case::overflow(EarlyFailure::Overflow)]
    #[case::second_book(EarlyFailure::SecondBook)]
    #[case::tick_size_change(EarlyFailure::TickSizeChange)]
    #[case::parse_error(EarlyFailure::ParseError)]
    #[tokio::test]
    async fn early_snapshot_overflow_or_invalidation_returns_snapshot_lost(
        #[case] failure: EarlyFailure,
    ) {
        let (mut handler, _, raw_tx, subscriptions, _) = test_market_feed().await;
        let epoch = handler.current_epoch().unwrap();
        subscriptions.mark_subscribe(MARKET_ASSET_ID);

        let cycle = stall_cycle(&mut handler, cycle_asset_ids(), true).await;
        send_text(&raw_tx, epoch, book_json(MARKET_ASSET_ID, "2000", "0.50"));

        match failure {
            EarlyFailure::Overflow => {
                for i in 1..BOOK_PREFIX_MESSAGES_MAX {
                    send_text(
                        &raw_tx,
                        epoch,
                        price_change_json(&format!("{}", 2000 + i), &[(MARKET_ASSET_ID, "0.51")]),
                    );
                }
                send_text(
                    &raw_tx,
                    epoch,
                    price_change_json("9999", &[(MARKET_ASSET_ID, "0.52"), ("other", "0.33")]),
                );
                assert!(matches!(
                    next_msg(&mut handler).await,
                    PolymarketWsMessage::Market(MarketWsMessage::PriceChange(quotes))
                        if quotes.price_changes.len() == 1 && quotes.price_changes[0].asset_id == "other"
                ));
            }
            EarlyFailure::SecondBook => {
                send_text(&raw_tx, epoch, book_json(MARKET_ASSET_ID, "2001", "0.51"));
            }
            EarlyFailure::TickSizeChange => {
                send_text(
                    &raw_tx,
                    epoch,
                    include_str!("../../test_data/ws_market_tick_size_msg.json").to_string(),
                );
                assert!(matches!(
                    next_msg(&mut handler).await,
                    PolymarketWsMessage::Market(MarketWsMessage::TickSizeChange(_))
                ));
            }
            EarlyFailure::ParseError => send_text(&raw_tx, epoch, "{not-json".to_string()),
        }

        assert!(cycle.gate.lock().is_closed());
        cycle.receipt.send(Ok(())).unwrap();

        assert!(matches!(
            drive_until_response(&mut handler, cycle.response).await,
            CycleMarketOutcome::SnapshotLost
        ));
        assert!(cycle.gate.lock().is_closed());
        assert_next_pending(&mut handler).await;

        handler.client.as_ref().unwrap().disconnect().await;
    }

    #[derive(Clone, Copy)]
    enum CyclePoint {
        Queued,
        MidLeg1,
        MidLeg2,
    }

    #[derive(Clone, Copy)]
    enum CycleAbort {
        Cancel,
        Unsubscribe,
    }

    #[rstest]
    #[case::queued_cancel(CyclePoint::Queued, CycleAbort::Cancel)]
    #[case::queued_unsubscribe(CyclePoint::Queued, CycleAbort::Unsubscribe)]
    #[case::leg1_cancel(CyclePoint::MidLeg1, CycleAbort::Cancel)]
    #[case::leg1_unsubscribe(CyclePoint::MidLeg1, CycleAbort::Unsubscribe)]
    #[case::leg2_cancel(CyclePoint::MidLeg2, CycleAbort::Cancel)]
    #[case::leg2_unsubscribe(CyclePoint::MidLeg2, CycleAbort::Unsubscribe)]
    #[tokio::test]
    async fn cycle_cancel_and_undesired_transitions(
        #[case] point: CyclePoint,
        #[case] abort: CycleAbort,
    ) {
        let (mut handler, cmd_tx, raw_tx, subscriptions, messages) = test_market_feed().await;
        let epoch = handler.current_epoch().unwrap();
        subscriptions.mark_subscribe(MARKET_ASSET_ID);

        let (gate, mut response, mut receipt, blocker) = match point {
            CyclePoint::Queued => {
                handler.queue_subscribe_market(vec!["blocker".to_string()], None);
                let blocker = stall_front_write(&mut handler);
                let (cancel, gate, response) = queue_cycle_cmd(&cmd_tx, cycle_asset_ids());
                assert_next_pending(&mut handler).await;

                match abort {
                    CycleAbort::Cancel => cancel.cancel(),
                    CycleAbort::Unsubscribe => {
                        cmd_tx
                            .send(HandlerCommand::UnsubscribeMarket(cycle_asset_ids()))
                            .unwrap();
                        assert_next_pending(&mut handler).await;
                        assert!(
                            !handler
                                .pending_sends
                                .iter()
                                .any(|p| matches!(p, PendingSend::Cycle(_)))
                        );
                    }
                }
                (gate, response, None, Some(blocker))
            }
            CyclePoint::MidLeg1 | CyclePoint::MidLeg2 => {
                let is_leg2 = matches!(point, CyclePoint::MidLeg2);
                let cycle = stall_cycle(&mut handler, cycle_asset_ids(), is_leg2).await;

                if is_leg2 {
                    wait_for_recorded_messages(&messages, 1).await;
                    send_text(&raw_tx, epoch, book_json(MARKET_ASSET_ID, "2000", "0.50"));
                    assert_next_pending(&mut handler).await;
                }

                match abort {
                    CycleAbort::Cancel => cycle.cancel.cancel(),
                    CycleAbort::Unsubscribe => cmd_tx
                        .send(HandlerCommand::UnsubscribeMarket(cycle_asset_ids()))
                        .unwrap(),
                }
                (cycle.gate, cycle.response, Some(cycle.receipt), None)
            }
        };

        if let Some(blocker) = blocker {
            blocker.send(Ok(())).unwrap();
        }

        // MidLeg2 reuses its in-flight subscribe write (preserving initial-subscribe heartbeat/framing)
        if matches!(point, CyclePoint::MidLeg2) && matches!(abort, CycleAbort::Cancel) {
            assert_next_pending(&mut handler).await;
            assert!(response.try_recv().is_err());
            receipt.take().unwrap().send(Ok(())).unwrap();
        }

        let outcome = drive_until_response(&mut handler, response).await;
        assert!(gate.lock().is_closed());

        if matches!(point, CyclePoint::MidLeg2)
            && let Some(receipt) = receipt.take()
        {
            receipt.send(Ok(())).unwrap();
        }
        flush_pending_sends(&mut handler).await;

        match abort {
            CycleAbort::Cancel => {
                assert!(matches!(outcome, CycleMarketOutcome::Cancelled));
                assert_desired(&handler, &subscriptions);

                match point {
                    CyclePoint::Queued => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        assert!(messages.lock().is_empty());
                    }
                    CyclePoint::MidLeg1 => {
                        wait_for_recorded_messages(&messages, 1).await;
                        assert_eq!(frame_kind(&messages.lock()[0]), "subscribe");
                    }
                    CyclePoint::MidLeg2 => {
                        assert!(handler.has_initial_market_subscribe(epoch));
                        handler.queue_subscribe_market(vec!["next".to_string()], None);
                        flush_pending_sends(&mut handler).await;
                        wait_for_recorded_messages(&messages, 2).await;
                        assert_eq!(
                            serde_json::from_str::<Value>(&messages.lock()[1]).unwrap(),
                            json!({"assets_ids": ["next"], "operation": "subscribe", "initial_dump": true}),
                        );
                    }
                }
            }
            CycleAbort::Unsubscribe => {
                assert!(matches!(outcome, CycleMarketOutcome::NotDesired));
                assert!(!handler.market_subscription_desired(MARKET_ASSET_ID));
                let expected = if matches!(point, CyclePoint::MidLeg2) {
                    2
                } else {
                    1
                };
                wait_for_recorded_messages(&messages, expected).await;
                assert!(
                    messages
                        .lock()
                        .iter()
                        .all(|frame| frame_kind(frame) == "unsubscribe")
                );

                if matches!(point, CyclePoint::MidLeg2) {
                    assert!(handler.has_initial_market_subscribe(epoch));
                    handler.queue_subscribe_market(vec!["next".to_string()], None);
                    flush_pending_sends(&mut handler).await;
                    wait_for_recorded_messages(&messages, 3).await;
                    assert_eq!(
                        serde_json::from_str::<Value>(&messages.lock()[2]).unwrap(),
                        json!({"assets_ids": ["next"], "operation": "subscribe", "initial_dump": true}),
                    );
                }
            }
        }

        assert_next_pending(&mut handler).await;
        handler.client.as_ref().unwrap().disconnect().await;
    }

    #[rstest]
    #[tokio::test]
    async fn cycle_leg2_send_failure_restores_subscription() {
        let (mut handler, _, raw_tx, subscriptions, messages) = test_market_feed().await;
        let epoch = handler.current_epoch().unwrap();
        subscriptions.mark_subscribe(MARKET_ASSET_ID);

        let cycle = stall_cycle(&mut handler, cycle_asset_ids(), true).await;
        wait_for_recorded_messages(&messages, 1).await;
        send_text(&raw_tx, epoch, book_json(MARKET_ASSET_ID, "2000", "0.50"));
        assert_next_pending(&mut handler).await;

        drop(cycle.receipt);
        handler.advance_pending_send(Some(Err(SendError::BufferFull)));

        // Stall the restore write and verify Book for the cycling asset stays suppressed while Restoring
        let (restore_tx, restore_rx) = tokio::sync::oneshot::channel();
        let Some(PendingSend::Cycle(pending)) = handler.pending_sends.front_mut() else {
            panic!("expected restoring cycle");
        };
        let CycleStage::Restoring { send, .. } = &mut pending.stage else {
            panic!("expected restoring stage");
        };
        let real_send = std::mem::replace(send, Box::pin(std::future::pending()));
        *send = Box::pin(async move {
            restore_rx.await.unwrap();
            real_send.await
        });

        send_text(&raw_tx, epoch, book_json(MARKET_ASSET_ID, "2001", "0.51"));
        send_text(&raw_tx, epoch, book_json("other", "2002", "0.31"));
        assert!(matches!(
            next_msg(&mut handler).await,
            PolymarketWsMessage::Market(MarketWsMessage::Book(book)) if book.asset_id == "other"
        ));

        restore_tx.send(()).unwrap();
        assert!(matches!(
            drive_until_response(&mut handler, cycle.response).await,
            CycleMarketOutcome::SendFailed(SendError::BufferFull)
        ));
        assert!(cycle.gate.lock().is_closed());
        assert_desired(&handler, &subscriptions);

        wait_for_recorded_messages(&messages, 2).await;
        let frames = messages.lock().clone();
        assert_eq!(frame_kind(&frames[0]), "unsubscribe");
        assert_eq!(frame_kind(&frames[1]), "subscribe");
        assert_next_pending(&mut handler).await;

        handler.client.as_ref().unwrap().disconnect().await;
    }

    #[rstest]
    #[case::epoch_change_before_reconnected(true)]
    #[case::reconnected_while_stalled(false)]
    #[tokio::test]
    async fn reconnect_and_epoch_change_abort_in_flight_and_queued_writes(
        #[case] resolve_receipt: bool,
    ) {
        let (mut handler, cmd_tx, raw_tx, subscriptions, messages) = test_market_feed().await;
        let epoch = handler.current_epoch().unwrap();
        let epoch_atomic = handler.client.as_ref().unwrap().connection_epoch_atomic();
        subscriptions.mark_subscribe(MARKET_ASSET_ID);

        let cycle1 = stall_cycle(&mut handler, cycle_asset_ids(), true).await;
        wait_for_recorded_messages(&messages, 1).await;
        send_text(&raw_tx, epoch, book_json(MARKET_ASSET_ID, "2000", "0.50"));
        assert_next_pending(&mut handler).await;

        // Queue a cycle and subscribe behind cycle1; neither may write onto epoch+1 before RECONNECTED
        let (_, _, response_q) = queue_cycle_cmd(&cmd_tx, cycle_asset_ids());
        cmd_tx
            .send(HandlerCommand::SubscribeMarket(vec!["second".to_string()]))
            .unwrap();
        assert_next_pending(&mut handler).await;
        assert_eq!(handler.pending_sends.len(), 3);

        messages.lock().clear();
        let next_epoch = epoch + 1;
        epoch_atomic.store(next_epoch, Ordering::Release);
        let _receipt = if resolve_receipt {
            cycle1.receipt.send(Ok(())).unwrap();
            None
        } else {
            Some(cycle1.receipt)
        };
        send_text(&raw_tx, next_epoch, RECONNECTED.to_string());

        assert!(matches!(
            next_msg(&mut handler).await,
            PolymarketWsMessage::Reconnected { .. }
        ));
        send_text(&raw_tx, epoch, book_json(MARKET_ASSET_ID, "2001", "0.51"));
        raw_tx.send((epoch, Message::Close(None))).unwrap();
        assert_next_pending(&mut handler).await;
        assert!(matches!(
            cycle1.response.await.unwrap(),
            CycleMarketOutcome::ConnectionChanged
        ));
        assert!(matches!(
            response_q.await.unwrap(),
            CycleMarketOutcome::ConnectionChanged
        ));
        assert!(cycle1.gate.lock().is_closed());

        flush_pending_sends(&mut handler).await;
        wait_for_recorded_messages(&messages, 1).await;
        assert_eq!(messages.lock().len(), 1);

        let replay: Value = serde_json::from_str(&messages.lock()[0]).unwrap();
        assert_eq!(replay.get("type").and_then(Value::as_str), Some("market"));
        let mut assets = frame_assets(&messages.lock()[0]);
        assets.sort();
        let mut expected = vec![MARKET_ASSET_ID.to_string(), "second".to_string()];
        expected.sort();
        assert_eq!(assets, expected);

        handler.client.as_ref().unwrap().disconnect().await;
    }

    #[rstest]
    #[tokio::test]
    async fn pre_write_book_is_suppressed_while_cycle_queued_or_in_leg1() {
        let (mut handler, cmd_tx, raw_tx, subscriptions, _) = test_market_feed().await;
        let epoch = handler.current_epoch().unwrap();
        subscriptions.mark_subscribe(MARKET_ASSET_ID);

        // Hold an earlier write so the cycle sits in CycleStage::Queued
        handler.queue_subscribe_market(vec!["blocker".to_string()], None);
        let blocker = stall_front_write(&mut handler);
        let (_, gate, response) = queue_cycle_cmd(&cmd_tx, cycle_asset_ids());
        assert_next_pending(&mut handler).await;

        send_text(&raw_tx, epoch, book_json(MARKET_ASSET_ID, "1000", "0.40"));
        send_text(&raw_tx, epoch, book_json("other", "1001", "0.30"));
        assert!(matches!(
            next_msg(&mut handler).await,
            PolymarketWsMessage::Market(MarketWsMessage::Book(book)) if book.asset_id == "other"
        ));

        // Complete the front write so the cycle enters Leg 1; stall Leg 1 and verify suppression
        drop(blocker);
        handler.advance_pending_send(Some(Ok(())));
        handler.prepare_front_pending_send();
        let (leg1_tx, leg1_rx) = tokio::sync::oneshot::channel();
        let Some(PendingSend::Cycle(cycle)) = handler.pending_sends.front_mut() else {
            panic!("expected cycle in leg 1");
        };
        let CycleStage::Leg1 { send, .. } = &mut cycle.stage else {
            panic!("expected leg 1 stage");
        };
        *send = Box::pin(async move { leg1_rx.await.unwrap() });

        send_text(&raw_tx, epoch, book_json(MARKET_ASSET_ID, "1002", "0.41"));
        send_text(&raw_tx, epoch, book_json("other", "1003", "0.31"));
        assert!(matches!(
            next_msg(&mut handler).await,
            PolymarketWsMessage::Market(MarketWsMessage::Book(book)) if book.asset_id == "other"
        ));
        assert!(gate.lock().is_closed());

        leg1_tx.send(Ok(())).unwrap();
        assert!(matches!(
            drive_until_response(&mut handler, response).await,
            CycleMarketOutcome::Completed
        ));
        assert!(!gate.lock().is_closed());
        assert_next_pending(&mut handler).await;

        handler.client.as_ref().unwrap().disconnect().await;
    }

    #[rstest]
    #[case::leg1(false)]
    #[case::leg2(true)]
    #[tokio::test]
    async fn disconnect_aborts_in_flight_and_queued_writes(#[case] leg2: bool) {
        let (mut handler, cmd_tx, raw_tx, subscriptions, _) = test_market_feed().await;
        let epoch = handler.current_epoch().unwrap();
        subscriptions.mark_subscribe(MARKET_ASSET_ID);
        subscriptions.confirm_subscribe(MARKET_ASSET_ID);
        subscriptions.mark_subscribe("third");
        subscriptions.confirm_subscribe("third");

        let cycle1 = stall_cycle(&mut handler, cycle_asset_ids(), leg2).await;
        send_text(&raw_tx, epoch, book_json(MARKET_ASSET_ID, "2000", "0.50"));
        let (_, _, response2) = queue_cycle_cmd(&cmd_tx, cycle_asset_ids());
        cmd_tx
            .send(HandlerCommand::SubscribeMarket(vec!["second".to_string()]))
            .unwrap();
        cmd_tx
            .send(HandlerCommand::UnsubscribeMarket(vec!["third".to_string()]))
            .unwrap();
        assert_next_pending(&mut handler).await;
        assert_eq!(handler.pending_sends.len(), 4);

        cmd_tx.send(HandlerCommand::Disconnect).unwrap();
        assert!(handler.next().await.is_none());
        assert!(handler.is_stopped());
        assert!(cycle1.gate.lock().is_closed());
        assert!(matches!(
            cycle1.response.await.unwrap(),
            CycleMarketOutcome::SendFailed(SendError::Closed)
        ));
        assert!(matches!(
            response2.await.unwrap(),
            CycleMarketOutcome::SendFailed(SendError::Closed)
        ));
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        assert_eq!(subscriptions.len(), 0);
        assert!(handler.market_subscription_desired(MARKET_ASSET_ID));
        assert!(handler.market_subscription_desired("second"));
        assert!(!handler.market_subscription_desired("third"));
    }

    #[rstest]
    #[tokio::test]
    async fn closed_channels_stop_handler_even_with_scheduled_heartbeat() {
        let (mut handler, cmd_tx, raw_tx, _, messages) = test_market_feed().await;
        let epoch = handler.current_epoch().unwrap();
        tokio::time::pause();
        handler.schedule_market_heartbeat(epoch);
        tokio::time::advance(Duration::from_secs(POLYMARKET_HEARTBEAT_SECS)).await;
        drop((cmd_tx, raw_tx));

        assert!(
            tokio::time::timeout(Duration::from_secs(1), handler.next())
                .await
                .unwrap()
                .is_none()
        );
        assert!(messages.lock().is_empty());
        handler.client.as_ref().unwrap().disconnect().await;
    }

    #[rstest]
    #[tokio::test]
    async fn multi_asset_cycle_mid_leg2_unsubscribe_waits_for_restore() {
        let (mut handler, cmd_tx, _raw_tx, subscriptions, _) = test_market_feed().await;
        subscriptions.mark_subscribe(MARKET_ASSET_ID);
        subscriptions.mark_subscribe("second");

        let mut cycle = stall_cycle(
            &mut handler,
            vec![MARKET_ASSET_ID.to_string(), "second".to_string()],
            true,
        )
        .await;

        cmd_tx
            .send(HandlerCommand::UnsubscribeMarket(vec![
                MARKET_ASSET_ID.to_string(),
            ]))
            .unwrap();
        assert_next_pending(&mut handler).await;
        assert!(cycle.response.try_recv().is_err());

        cycle.receipt.send(Ok(())).unwrap();
        assert!(matches!(
            drive_until_response(&mut handler, cycle.response).await,
            CycleMarketOutcome::NotDesired
        ));
        assert!(!handler.market_subscription_desired(MARKET_ASSET_ID));
        assert!(handler.market_subscription_desired("second"));
        handler.client.as_ref().unwrap().disconnect().await;
    }

    #[rstest]
    #[tokio::test]
    async fn heartbeat_does_not_queue_duplicates_while_write_stalled() {
        let (mut handler, _cmd_tx, _raw_tx, _, _) = test_market_feed().await;
        let epoch = handler.current_epoch().unwrap();

        tokio::time::pause();
        handler.queue_subscribe_market(vec![MARKET_ASSET_ID.to_string()], None);
        let _receipt = stall_front_write(&mut handler);
        handler.schedule_market_heartbeat(epoch);

        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(POLYMARKET_HEARTBEAT_SECS)).await;
            assert_next_pending(&mut handler).await;
        }

        assert_eq!(handler.pending_sends.len(), 2);
        handler.client.as_ref().unwrap().disconnect().await;
    }

    #[rstest]
    #[tokio::test]
    async fn queued_unsubscribe_prevents_stale_confirm_before_resubscribe() {
        let (mut handler, cmd_tx, raw_tx, subscriptions, _) = test_market_feed().await;
        let epoch = handler.current_epoch().unwrap();

        handler.queue_subscribe_market(vec![MARKET_ASSET_ID.to_string()], None);
        let _first_receipt = stall_front_write(&mut handler);
        cmd_tx
            .send(HandlerCommand::SubscribeMarket(vec!["other".to_string()]))
            .unwrap();
        cmd_tx
            .send(HandlerCommand::UnsubscribeMarket(cycle_asset_ids()))
            .unwrap();
        cmd_tx
            .send(HandlerCommand::SubscribeMarket(cycle_asset_ids()))
            .unwrap();
        assert_next_pending(&mut handler).await;

        handler.advance_pending_send(Some(Ok(())));
        let other_receipt = stall_front_write(&mut handler);

        send_text(&raw_tx, epoch, book_json(MARKET_ASSET_ID, "1000", "0.40"));
        assert!(matches!(
            next_msg(&mut handler).await,
            PolymarketWsMessage::Market(MarketWsMessage::Book(_))
        ));
        assert_eq!(subscriptions.len(), 0);
        assert!(
            subscriptions
                .pending_subscribe_topics()
                .contains(&MARKET_ASSET_ID.to_string())
        );

        other_receipt.send(Ok(())).unwrap();
        flush_pending_sends(&mut handler).await;
        send_text(&raw_tx, epoch, book_json(MARKET_ASSET_ID, "2000", "0.50"));
        assert!(matches!(
            next_msg(&mut handler).await,
            PolymarketWsMessage::Market(MarketWsMessage::Book(_))
        ));
        assert_eq!(subscriptions.len(), 1);
        handler.client.as_ref().unwrap().disconnect().await;
    }

    #[rstest]
    #[tokio::test]
    async fn earlier_unsubscribe_does_not_confirm_later_queued_unsubscribe() {
        let (mut handler, cmd_tx, _raw_tx, subscriptions, _) = test_market_feed().await;
        subscriptions.mark_subscribe(MARKET_ASSET_ID);
        subscriptions.confirm_subscribe(MARKET_ASSET_ID);

        handler.queue_unsubscribe_market(cycle_asset_ids());
        let _first_receipt = stall_front_write(&mut handler);
        cmd_tx
            .send(HandlerCommand::SubscribeMarket(cycle_asset_ids()))
            .unwrap();
        cmd_tx
            .send(HandlerCommand::UnsubscribeMarket(cycle_asset_ids()))
            .unwrap();
        assert_next_pending(&mut handler).await;

        handler.advance_pending_send(Some(Ok(())));
        assert_eq!(
            subscriptions.pending_unsubscribe_topics(),
            vec![MARKET_ASSET_ID]
        );

        flush_pending_sends(&mut handler).await;
        assert!(subscriptions.pending_unsubscribe_topics().is_empty());
        handler.client.as_ref().unwrap().disconnect().await;
    }

    #[rstest]
    #[tokio::test]
    async fn undesired_cycle_is_rejected_on_arrival_and_not_resurrected() {
        let (mut handler, cmd_tx, _raw_tx, subscriptions, messages) = test_market_feed().await;
        subscriptions.mark_subscribe(MARKET_ASSET_ID);

        handler.queue_subscribe_market(vec!["blocker".to_string()], None);
        let blocker = stall_front_write(&mut handler);
        cmd_tx
            .send(HandlerCommand::UnsubscribeMarket(cycle_asset_ids()))
            .unwrap();
        let (_, gate, response) = queue_cycle_cmd(&cmd_tx, cycle_asset_ids());
        cmd_tx
            .send(HandlerCommand::SubscribeMarket(cycle_asset_ids()))
            .unwrap();
        assert_next_pending(&mut handler).await;

        assert!(matches!(
            response.await.unwrap(),
            CycleMarketOutcome::NotDesired
        ));
        assert!(gate.lock().is_closed());
        assert!(
            !handler
                .pending_sends
                .iter()
                .any(|p| matches!(p, PendingSend::Cycle(_)))
        );

        blocker.send(Ok(())).unwrap();
        flush_pending_sends(&mut handler).await;
        wait_for_recorded_messages(&messages, 2).await;
        let recorded = messages.lock().clone();
        let kinds: Vec<&str> = recorded.iter().map(|f| frame_kind(f)).collect();
        assert_eq!(kinds, ["unsubscribe", "subscribe"]);
        handler.client.as_ref().unwrap().disconnect().await;
    }

    #[rstest]
    #[tokio::test]
    async fn new_handler_pins_epoch_zero_until_reconnected_marker() {
        let (url, messages) = recording_server().await;
        let client = recording_client(url).await;
        client.connection_epoch_atomic().store(1, Ordering::Release);
        let (mut handler, cmd_tx, raw_tx, _) = market_handler_with_cmd_tx(client);

        cmd_tx
            .send(HandlerCommand::SubscribeMarket(cycle_asset_ids()))
            .unwrap();
        assert_next_pending(&mut handler).await;
        assert!(handler.pending_sends.is_empty());
        assert!(messages.lock().is_empty());

        send_text(&raw_tx, 1, RECONNECTED.to_string());
        assert!(matches!(
            next_msg(&mut handler).await,
            PolymarketWsMessage::Reconnected { .. }
        ));
        flush_pending_sends(&mut handler).await;
        wait_for_recorded_messages(&messages, 1).await;
        assert_eq!(
            serde_json::from_str::<Value>(&messages.lock()[0]).unwrap(),
            json!({"assets_ids": [MARKET_ASSET_ID], "type": "market", "initial_dump": true}),
        );
        handler.client.as_ref().unwrap().disconnect().await;
    }

    #[rstest]
    #[case::fresh_initial_succeeds(false, true)]
    #[case::fresh_initial_fails(false, false)]
    #[case::reconnected_initial_succeeds(true, true)]
    #[case::reconnected_initial_fails(true, false)]
    #[tokio::test]
    async fn queued_subscribes_choose_initial_vs_incremental_framing_at_start(
        #[case] reconnected: bool,
        #[case] first_succeeds: bool,
    ) {
        let (mut handler, cmd_tx, raw_tx, _, messages) = test_market_feed().await;
        let epoch = handler.current_epoch().unwrap();
        let epoch_atomic = handler.client.as_ref().unwrap().connection_epoch_atomic();

        if reconnected {
            handler.queue_subscribe_market(vec!["first".to_string()], None);
            flush_pending_sends(&mut handler).await;
            wait_for_recorded_messages(&messages, 1).await;
            messages.lock().clear();

            epoch_atomic.store(epoch + 1, Ordering::Release);
            send_text(&raw_tx, epoch + 1, RECONNECTED.to_string());
            assert!(matches!(
                next_msg(&mut handler).await,
                PolymarketWsMessage::Reconnected { .. }
            ));
        } else {
            handler.queue_subscribe_market(vec!["first".to_string()], None);
        }

        let first_receipt = stall_front_write(&mut handler);
        cmd_tx
            .send(HandlerCommand::SubscribeMarket(vec!["second".to_string()]))
            .unwrap();
        assert_next_pending(&mut handler).await;
        assert_eq!(handler.pending_sends.len(), 2);

        let result = if first_succeeds {
            Ok(())
        } else {
            Err(SendError::BufferFull)
        };
        first_receipt.send(result).unwrap();
        flush_pending_sends(&mut handler).await;
        wait_for_recorded_messages(&messages, 1).await;

        let expected = if first_succeeds {
            json!({"assets_ids": ["second"], "operation": "subscribe", "initial_dump": true})
        } else {
            json!({"assets_ids": ["second"], "type": "market", "initial_dump": true})
        };
        assert_eq!(
            serde_json::from_str::<Value>(&messages.lock()[0]).unwrap(),
            expected,
        );

        handler.client.as_ref().unwrap().disconnect().await;
    }
}
