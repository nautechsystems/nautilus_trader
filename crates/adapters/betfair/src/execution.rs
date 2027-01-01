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

//! Live execution client for the Betfair adapter.
//!
//! # Submission gate
//!
//! The client halts new-order submissions whenever the execution stream is unavailable or
//! recovering. `submit_order` and `submit_order_list` emit `OrderDenied` with
//! `STREAM_RECONCILING`, while cancel and modify commands remain available. Transport availability
//! alone does not reopen the gate: an active replacement socket remains halted until the order
//! subscription is current and the matching recovery task dispatches mass status.
//!
//! # Reconnect recovery
//!
//! A transport loss or server `connectionClosed` status advances the reconciliation generation
//! immediately. A replacement `Connection` raises `pending_resync`; a complete `SUB_IMAGE` or
//! `RESUB_DELTA` queues the current generation once. Subsequent OCMs remain buffered until
//! `process_pending_resync` runs on the engine thread. Connectivity polling and command or report
//! entry points invoke it to synchronize OCM state from the cache and drain the buffer.
//!
//! The recovery task attempts to refresh the session, requests account state on a best-effort basis,
//! and builds a mass status from `list_current_orders`. Recovery uses match-time ordering and
//! bounded retries to include fills that completed and rolled off the unmatched book during the
//! gap.
//!
//! Mass-status dispatch, fill-deduplication commit, and gate reopening share one generation check;
//! the task does not wait for a separate cache-application acknowledgement. A newer transport loss
//! or replacement connection cancels older work. Failed authentication, exhausted recovery, or a
//! failed report dispatch leaves the gate closed until a later reconnect succeeds or the client
//! disconnects. A keep-alive failure other than explicit `LoginFailed` continues recovery with the
//! retained session.
//!
//! # Modify reconciliation
//!
//! An ambiguous replace or quantity reduction remains pending until OCM or `listCurrentOrders`
//! confirms it; only a fully paginated response can prove the original order non-actionable.
//! Reconciliation emits the resulting `OrderUpdated` directly and withholds active reports that
//! would reapply or contradict that update. A terminal replacement report follows its
//! `OrderUpdated` through the normal report path and enters terminal retention. A terminal reduction
//! needs no preceding update; its confirmed quantity overrides Betfair's original stake in that
//! report and later reports.
//!
//! Owned report tasks collect HTTP evidence without the live cache. Their core-thread continuation
//! resolves identities and pending modifications against current OCM state. Ambiguous-replace
//! rejections cover only the pending replacements captured during collection. The continuation
//! queues modification events; only the execution engine applies those events.

use std::{
    fmt,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use async_trait::async_trait;
use nautilus_common::{
    cache::Cache,
    clients::{ExecutionClient, ExecutionReportTask},
    live::{
        runner::{get_data_event_sender, get_exec_event_sender},
        sender::EventSender,
    },
    messages::{
        DataEvent, ExecutionReport,
        execution::{
            BatchCancelOrders, CancelAllOrders, CancelOrder, GenerateFillReports,
            GenerateOrderStatusReport, GenerateOrderStatusReports, GeneratePositionStatusReports,
            ModifyOrder, QueryOrder, SubmitOrder, SubmitOrderList,
        },
    },
};
use nautilus_core::{
    DurationNanos, Params, UUID4, UnixNanos,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::{
    ExecutionClientCore, ExecutionEventEmitter, SocketControl,
    execution::{failure::CommandFailure, reports::retain_order_status_reports},
    task::{TaskGroup, TaskGroupGuard},
};
use nautilus_model::{
    accounts::AccountAny,
    data::Data,
    enums::{AccountType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, TimeInForce},
    events::{
        AccountState, OrderAccepted, OrderCanceled, OrderDeniedReason, OrderEventAny,
        OrderFillVoided, OrderFilled, OrderModifyRejected, OrderUpdated,
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, StrategyId, TradeId, Venue, VenueOrderId,
    },
    instruments::InstrumentAny,
    orders::{Order, OrderAny},
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, Currency, MarginBalance, Price, Quantity},
};
use nautilus_network::{SocketState, SocketStateSink};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::{
    common::{
        consts::{
            BETFAIR_VENUE, METHOD_CANCEL_ORDERS, METHOD_GET_ACCOUNT_FUNDS,
            METHOD_LIST_CURRENT_ORDERS, METHOD_LIST_EVENTS, METHOD_LIST_MARKET_CATALOGUE,
            METHOD_PLACE_ORDERS, METHOD_REPLACE_ORDERS,
        },
        credential::BetfairCredential,
        enums::{
            BetfairOrderStatus, BetfairOrderType, BetfairSide, BetfairTimeInForce, ChangeType,
            ExecutionReportErrorCode, ExecutionReportStatus, InstructionReportErrorCode,
            InstructionReportStatus, OrderBy, OrderProjection, PersistenceType, SegmentType,
            SortDir, StreamingOrderStatus, StreamingSide,
        },
        parse::{
            extract_market_id, extract_selection_id, make_customer_order_ref, make_instrument_id,
            normalize_betfair_quantity, parse_account_state, parse_betfair_price,
            parse_betfair_quantity, parse_betfair_timestamp, parse_millis_timestamp,
        },
        types::{BetId, OrderSyncEntry, SelectionId},
    },
    config::BetfairExecutionClientConfig,
    data::custom_data_with_instrument,
    data_types::{BetfairOrderVoided, register_betfair_custom_data},
    http::{
        client::BetfairHttpClient,
        error::BetfairHttpError,
        models::{
            AccountFundsResponse, CancelExecutionReport, CancelInstruction, CancelOrdersParams,
            CurrentOrderSummary, CurrentOrderSummaryReport, Event, LimitOnCloseOrder, LimitOrder,
            ListCurrentOrdersParams, ListMarketCatalogueParams, MarketCatalogue, MarketFilter,
            MarketOnCloseOrder, MarketVersion, PlaceExecutionReport, PlaceInstruction,
            PlaceInstructionReport, PlaceOrdersParams, ReplaceExecutionReport, ReplaceInstruction,
            ReplaceInstructionReport, ReplaceOrdersParams, TimeRange,
        },
        parse::{parse_current_order_fill_report, parse_current_order_report},
    },
    stream::{
        USER_STREAMS_ENDPOINT,
        client::{BetfairStreamClient, HeartbeatTimeoutSource, StreamMessageHandler},
        config::BetfairStreamConfig,
        messages::{OCM, OrderMarketChange, OrderRunnerChange, StreamMessage, UnmatchedOrder},
        ocm::{CustomerOrderRefResolution, OcmState},
        parse::{
            FillTracker, FillVoidAllocation, has_cancel_quantity, is_resting_sp_bet,
            parse_order_status_report,
        },
    },
};

/// Betfair live execution client.
#[derive(Debug)]
pub struct BetfairExecutionClient {
    core: ExecutionClientCore,
    clock: &'static AtomicTime,
    emitter: ExecutionEventEmitter,
    http_client: Arc<BetfairHttpClient>,
    stream_client: Option<Arc<BetfairStreamClient>>,
    socket_control: Option<SocketControl>,
    credential: BetfairCredential,
    stream_config: BetfairStreamConfig,
    config: BetfairExecutionClientConfig,
    currency: Currency,
    ocm_state: Arc<Mutex<OcmState>>,
    pending_resync: Arc<AtomicBool>,
    reconciliation_gate: Arc<ReconciliationGate>,
    replay_buffer: Arc<Mutex<Vec<ReceivedOcm>>>,
    session_tasks: TaskGroup,
    pending_tasks: TaskGroup,
    shutdown_errors: Vec<String>,
    account_refresh_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
}

impl BetfairExecutionClient {
    /// Creates a new [`BetfairExecutionClient`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if the client or stream configuration is invalid.
    pub fn new(
        core: ExecutionClientCore,
        http_client: BetfairHttpClient,
        credential: BetfairCredential,
        stream_config: BetfairStreamConfig,
        config: BetfairExecutionClientConfig,
        currency: Currency,
    ) -> anyhow::Result<Self> {
        config.validate()?;
        stream_config.validate()?;

        let clock = get_atomic_clock_realtime();
        let emitter = ExecutionEventEmitter::new(
            clock,
            core.trader_id,
            core.account_id,
            AccountType::Betting,
            None,
        );
        let socket_control = Some(SocketControl::new(
            core.client_id,
            Some(*BETFAIR_VENUE),
            USER_STREAMS_ENDPOINT,
        ));

        let session_tasks = TaskGroup::new();
        let pending_tasks = TaskGroup::new();

        Ok(Self {
            core,
            clock,
            emitter,
            http_client: Arc::new(http_client),
            stream_client: None,
            socket_control,
            credential,
            stream_config,
            config,
            currency,
            ocm_state: Arc::new(Mutex::new(OcmState::default())),
            pending_resync: Arc::new(AtomicBool::new(false)),
            reconciliation_gate: Arc::new(ReconciliationGate::default()),
            replay_buffer: Arc::new(Mutex::new(Vec::new())),
            session_tasks,
            pending_tasks,
            shutdown_errors: Vec::new(),
            account_refresh_tx: None,
        })
    }

    /// Returns true while new-order submissions are halted for stream recovery.
    #[must_use]
    pub fn is_reconciling(&self) -> bool {
        self.reconciliation_gate.is_halted()
    }

    /// Waits for the reconciliation halt state to equal `expected`.
    ///
    /// Returns immediately if the gate is already in the expected state; otherwise
    /// waits for a later transition. A transient expected state that is replaced
    /// before this task observes it can be missed because transitions are not
    /// recorded as history. This method has no internal timeout; callers wanting a
    /// bound should wrap it in [`tokio::time::timeout`].
    pub async fn wait_for_reconciliation_state(&self, expected: bool) {
        wait_for_reconciliation_state(&self.reconciliation_gate, expected).await;
    }

    fn submissions_halted(&self) -> bool {
        !self.core.session_established()
            || self.reconciliation_gate.is_halted()
            || self
                .stream_client
                .as_ref()
                .is_none_or(|client| !client.is_order_ready())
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
            log::warn!("Skipping Betfair {description} after shutdown began: {e}");
        }
    }

    fn reconcile_market_ids(&self) -> Option<Vec<String>> {
        if self.config.reconcile_market_ids_only
            && let Some(ids) = &self.config.reconcile_market_ids
        {
            return Some(ids.clone());
        }
        self.config.stream_market_ids_filter.clone()
    }

    /// Returns the market version for price protection on order placement.
    ///
    /// When `use_market_version` is enabled, reads the `version` field from
    /// the instrument's `info` metadata. Betfair lapses orders submitted with
    /// a stale version rather than matching against a moved book.
    fn get_market_version(&self, instrument_id: &InstrumentId) -> Option<MarketVersion> {
        if !self.config.use_market_version {
            return None;
        }

        let cache = self.core.cache();
        let instrument = cache.instrument(instrument_id)?;

        if let InstrumentAny::Betting(betting) = instrument {
            let version = betting.info.as_ref()?.get_i64("version")?;
            return Some(MarketVersion {
                version: Some(version),
            });
        }

        None
    }

    /// Pre-populates OCM state from cached orders to prevent duplicate fills
    /// and terminal events after reconnect.
    fn sync_ocm_state_from_cache(&self) {
        let cache = self.core.cache();
        let venue = *BETFAIR_VENUE;
        let orders = cache.orders(Some(&venue), None, None, None, None);
        let (active_orders, mut closed_orders): (Vec<_>, Vec<_>) =
            orders.into_iter().partition(|order| !order.is_closed());
        closed_orders.retain(|order| order.venue_order_id().is_some());
        closed_orders.sort_by_key(|order| (order.ts_last(), order.client_order_id()));
        let retained_closed_start = closed_orders
            .len()
            .saturating_sub(OcmState::DEDUP_RETENTION);
        let retained_orders = active_orders
            .into_iter()
            .chain(closed_orders.into_iter().skip(retained_closed_start))
            .collect::<Vec<_>>();

        let order_data = retained_orders
            .iter()
            .filter_map(|order| Self::order_sync_entry(order))
            .collect::<Vec<_>>();

        let mut state = self.ocm_state.lock();
        state.sync_from_orders(&order_data);
        Self::sync_cached_fills(
            &mut state,
            retained_orders
                .iter()
                .filter(|order| order.venue_order_id().is_some())
                .map(|order| &**order),
        );

        log::debug!("Synced OCM state from {} cached orders", order_data.len());
    }

    fn order_sync_entry(order: &OrderAny) -> Option<OrderSyncEntry> {
        let venue_order_id = order.venue_order_id()?;
        let (filled_qty, avg_px) = Self::current_order_fill_state(order, venue_order_id);
        let mut venue_order_ids = order
            .venue_order_ids()
            .into_iter()
            .map(ToString::to_string)
            .collect::<AHashSet<_>>();
        venue_order_ids.extend(
            order
                .events()
                .iter()
                .filter_map(|event| event.venue_order_id())
                .map(|venue_order_id| venue_order_id.to_string()),
        );
        let mut venue_order_ids = venue_order_ids.into_iter().collect::<Vec<_>>();
        venue_order_ids.sort_unstable();

        let trade_ids = order
            .trade_ids()
            .iter()
            .map(|trade_id| trade_id.to_string())
            .collect();

        Some(OrderSyncEntry {
            bet_id: venue_order_id.to_string(),
            venue_order_ids,
            client_order_id: order.client_order_id(),
            strategy_id: order.strategy_id(),
            filled_qty,
            avg_px,
            is_closed: order.is_closed(),
            trade_ids,
        })
    }

    fn current_order_fill_state(
        order: &OrderAny,
        venue_order_id: VenueOrderId,
    ) -> (Decimal, Decimal) {
        let events = order.events();
        let mut latest_px = AHashMap::new();
        let mut quantities = Vec::new();

        for event in &events {
            let OrderEventAny::Filled(fill) = event else {
                continue;
            };

            if fill.venue_order_id != venue_order_id {
                continue;
            }

            let price = fill.last_px.as_decimal();
            if latest_px.insert(fill.trade_id, price).is_some() {
                continue;
            }

            quantities.push((fill.trade_id, fill.last_qty.as_decimal()));
        }

        let mut voided_qty = AHashMap::new();

        for event in &events {
            let OrderEventAny::FillVoided(voided) = event else {
                continue;
            };

            voided_qty.insert(voided.trade_id, voided.voided_qty.as_decimal());
        }

        let surviving: Vec<(TradeId, Decimal)> = quantities
            .into_iter()
            .filter_map(|(trade_id, quantity)| {
                let remaining = quantity - voided_qty.get(&trade_id).copied().unwrap_or_default();
                (remaining > Decimal::ZERO).then_some((trade_id, remaining))
            })
            .collect();

        let filled_qty: Decimal = surviving.iter().map(|(_, quantity)| *quantity).sum();
        let notional: Decimal = surviving
            .iter()
            .map(|(trade_id, quantity)| *quantity * latest_px[trade_id])
            .sum();

        if filled_qty > Decimal::ZERO {
            return (filled_qty, notional / filled_qty);
        }

        if events
            .iter()
            .any(|event| matches!(event, OrderEventAny::Filled(_)))
        {
            return (Decimal::ZERO, Decimal::ZERO);
        }

        (
            order.filled_qty().as_decimal(),
            order.avg_px().unwrap_or(Decimal::ZERO),
        )
    }

    fn sync_cached_fills<'a>(state: &mut OcmState, orders: impl IntoIterator<Item = &'a OrderAny>) {
        let mut replay_fills = Vec::new();
        let mut latest_px = AHashMap::new();
        let mut voided_by_trade = AHashMap::new();

        for order in orders {
            for event in order.events() {
                match event {
                    OrderEventAny::Filled(fill) => {
                        let key = (fill.venue_order_id.to_string(), fill.trade_id);
                        if !latest_px.contains_key(&key) {
                            replay_fills.push((
                                key.0.clone(),
                                fill.trade_id,
                                fill.last_qty.as_decimal(),
                                fill.last_px,
                            ));
                        }

                        latest_px.insert(key, fill.last_px);
                    }
                    OrderEventAny::FillVoided(voided) => {
                        voided_by_trade.insert(
                            (voided.venue_order_id.to_string(), voided.trade_id),
                            voided.voided_qty.as_decimal(),
                        );
                    }
                    _ => {}
                }
            }
        }

        for (bet_id, trade_id, quantity, price) in replay_fills {
            let voided_qty = voided_by_trade
                .get(&(bet_id.clone(), trade_id))
                .copied()
                .unwrap_or(Decimal::ZERO);
            state
                .fill_tracker
                .sync_fill_lot(&bet_id, trade_id, quantity, price, voided_qty);
            if let Some(accounting_px) = latest_px.get(&(bet_id.clone(), trade_id))
                && *accounting_px != price
            {
                state
                    .fill_tracker
                    .set_accounting_px(&bet_id, trade_id, *accounting_px);
            }
        }

        state.fill_tracker.seed_missing_averages();
        let mut voided_by_bet = AHashMap::<String, Decimal>::new();

        for ((bet_id, _), voided_qty) in voided_by_trade {
            *voided_by_bet.entry(bet_id).or_default() += voided_qty;
        }

        for (bet_id, voided_qty) in voided_by_bet {
            state.fill_tracker.sync_voided_qty(&bet_id, voided_qty);
        }
    }

    /// Resyncs OCM state from cache and drains any OCMs the network handler
    /// buffered while waiting (cache is `!Send` so this must run on the
    /// engine thread).
    fn process_pending_resync(&self) {
        if !self.core.session_established() || self.reconciliation_gate.is_halted() {
            return;
        }

        if !self.pending_resync.load(Ordering::Acquire) {
            return;
        }

        let data_sender = get_data_event_sender();
        let market_ids_filter = self
            .config
            .stream_market_ids_filter
            .as_ref()
            .map(|ids| ids.iter().cloned().collect::<ahash::AHashSet<String>>());

        // Sync only at the start: per-iteration re-sync would clobber
        // tracker updates `process_ocm` just made with a staler cache view.
        self.sync_ocm_state_from_cache();

        loop {
            let mut buf = self.replay_buffer.lock();
            if buf.is_empty() {
                self.pending_resync.store(false, Ordering::Release);
                return;
            }

            let drained: Vec<ReceivedOcm> = std::mem::take(&mut *buf);
            drop(buf);

            for received in drained {
                Self::process_ocm(
                    &received,
                    self.core.account_id,
                    self.currency,
                    &self.emitter,
                    &self.ocm_state,
                    &data_sender,
                    market_ids_filter.as_ref(),
                    self.config.ignore_external_orders,
                    self.account_refresh_tx.as_ref(),
                );
            }
        }
    }

    /// Clears the resync flag and replay buffer so post-shutdown
    /// `is_connected()` polls don't dispatch buffered OCMs.
    fn clear_resync_state(&self) {
        let mut buf = self.replay_buffer.lock();
        buf.clear();
        self.pending_resync.store(false, Ordering::Release);

        self.reconciliation_gate.clear();
    }

    fn abort_pending_tasks(&self) {
        self.pending_tasks.begin_shutdown();
    }

    fn abort_session_tasks(&mut self) {
        self.session_tasks.begin_shutdown();
        self.account_refresh_tx = None;
    }

    async fn await_pending_tasks(&self) -> anyhow::Result<()> {
        self.pending_tasks.begin_shutdown();
        self.pending_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await
            .map_err(|e| anyhow::anyhow!("Failed to terminate Betfair execution tasks: {e}"))?;
        Ok(())
    }

    async fn await_session_tasks(&self) -> anyhow::Result<()> {
        self.session_tasks.begin_shutdown();
        self.session_tasks
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await
            .map_err(|e| anyhow::anyhow!("Failed to terminate Betfair session tasks: {e}"))?;
        Ok(())
    }

    async fn teardown_partial_connect(&mut self) -> anyhow::Result<()> {
        self.abort_session_tasks();
        self.abort_pending_tasks();

        if let Some(control) = &self.socket_control {
            control.deregister();
        }

        if let Some(client) = self.stream_client.as_ref() {
            match client.close().await {
                Ok(()) => self.stream_client = None,
                Err(e) => self
                    .shutdown_errors
                    .push(format!("stream shutdown failed: {e}")),
            }
        }

        self.http_client.disconnect().await;
        let (session_result, pending_result) =
            tokio::join!(self.await_session_tasks(), self.await_pending_tasks());
        self.core.clear_session_established();
        self.clear_resync_state();

        if let Err(e) = session_result {
            self.shutdown_errors.push(e.to_string());
        }

        if let Err(e) = pending_result {
            self.shutdown_errors.push(e.to_string());
        }

        if self.shutdown_errors.is_empty() {
            Ok(())
        } else {
            let errors = std::mem::take(&mut self.shutdown_errors);
            anyhow::bail!("Betfair execution shutdown failed: {}", errors.join("; "))
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn create_ocm_handler(
        emitter: ExecutionEventEmitter,
        account_id: AccountId,
        currency: Currency,
        ocm_state: Arc<Mutex<OcmState>>,
        data_sender: EventSender<DataEvent>,
        market_ids_filter: Option<ahash::AHashSet<String>>,
        ignore_external_orders: bool,
        reconnect_tx: tokio::sync::mpsc::UnboundedSender<u64>,
        queued_generation: Arc<AtomicU64>,
        pending_resync: Arc<AtomicBool>,
        reconciliation_gate: Arc<ReconciliationGate>,
        replay_buffer: Arc<Mutex<Vec<ReceivedOcm>>>,
        account_refresh_tx: tokio::sync::mpsc::UnboundedSender<()>,
        clock: &'static AtomicTime,
    ) -> StreamMessageHandler {
        let has_initial_connection = Arc::new(AtomicBool::new(false));
        let order_degraded = AtomicBool::new(false);

        Arc::new(move |msg: StreamMessage| {
            let ts_init = clock.get_time_ns();

            match msg {
                StreamMessage::OrderChange(ocm) => {
                    let complete =
                        ocm.segment_type.is_none() || ocm.segment_type == Some(SegmentType::SegEnd);
                    let current_image = ocm.status.is_none()
                        && matches!(ocm.ct, Some(ChangeType::SubImage | ChangeType::ResubDelta))
                        && complete;
                    let recovered_from_degradation = ocm.status.is_none()
                        && complete
                        && order_degraded.swap(false, Ordering::AcqRel);
                    if ocm.status == Some(503) && !order_degraded.swap(true, Ordering::AcqRel) {
                        reconciliation_gate.halt();
                        pending_resync.store(true, Ordering::Release);
                    }

                    if pending_resync.load(Ordering::Acquire)
                        && (current_image || recovered_from_degradation)
                    {
                        let generation = reconciliation_gate.current_generation();
                        if queued_generation.swap(generation, Ordering::AcqRel) != generation
                            && reconnect_tx.send(generation).is_err()
                        {
                            log::warn!("Failed to schedule Betfair reconnect reconciliation");
                        }
                    }

                    if ocm.status == Some(503) {
                        return;
                    }

                    if ocm.is_heartbeat() {
                        return;
                    }

                    let received = ReceivedOcm {
                        message: ocm,
                        ts_init,
                    };

                    // Lock spans the flag check so the drainer's clear-flag
                    // step cannot race a producer push
                    let mut buf = replay_buffer.lock();
                    if pending_resync.load(Ordering::Acquire) {
                        buf.push(received);
                        return;
                    }
                    drop(buf);

                    Self::process_ocm(
                        &received,
                        account_id,
                        currency,
                        &emitter,
                        &ocm_state,
                        &data_sender,
                        market_ids_filter.as_ref(),
                        ignore_external_orders,
                        Some(&account_refresh_tx),
                    );
                }
                StreamMessage::Connection(_) => {
                    order_degraded.store(false, Ordering::Release);
                    let initial = !has_initial_connection.swap(true, Ordering::SeqCst)
                        && !reconciliation_gate.is_halted();

                    if initial {
                        log::debug!("Betfair execution stream connected");
                    } else {
                        log::info!("Betfair execution stream reconnected");

                        if !reconciliation_gate.is_halted() {
                            reconciliation_gate.halt();
                        }
                        pending_resync.store(true, Ordering::Release);
                    }
                }
                StreamMessage::Status(status) => {
                    if status.connection_closed {
                        reconciliation_gate.halt();
                        pending_resync.store(true, Ordering::Release);
                        log::warn!(
                            "Betfair execution stream closed: {:?} - {:?}",
                            status.error_code,
                            status.error_message,
                        );
                    }
                }
                StreamMessage::MarketChange(_)
                | StreamMessage::RaceChange(_)
                | StreamMessage::CricketChange(_) => {}
            }
        })
    }

    #[expect(clippy::too_many_arguments)]
    fn process_ocm(
        received: &ReceivedOcm,
        account_id: AccountId,
        currency: Currency,
        emitter: &ExecutionEventEmitter,
        ocm_state: &Arc<Mutex<OcmState>>,
        data_sender: &EventSender<DataEvent>,
        market_ids_filter: Option<&ahash::AHashSet<String>>,
        ignore_external_orders: bool,
        account_refresh_tx: Option<&tokio::sync::mpsc::UnboundedSender<()>>,
    ) {
        let ocm = &received.message;
        let Some(order_changes) = &ocm.oc else {
            return;
        };

        let ts_event = parse_millis_timestamp(ocm.pt);
        let ts_init = received.ts_init;

        let context = OcmProcessingContext {
            account_id,
            currency,
            emitter,
            ocm_state,
            data_sender,
            ignore_external_orders,
            account_refresh_tx,
            ts_event,
            ts_init,
        };

        for omc in order_changes {
            Self::process_order_market_change(omc, market_ids_filter, &context);
        }
    }

    fn process_order_market_change(
        omc: &OrderMarketChange,
        market_ids_filter: Option<&ahash::AHashSet<String>>,
        context: &OcmProcessingContext<'_>,
    ) {
        if market_ids_filter.is_some_and(|filter| !filter.contains(&omc.id)) {
            return;
        }

        for runner_change in omc.orc.as_deref().unwrap_or_default() {
            Self::process_order_runner_change(&omc.id, runner_change, context);
        }
    }

    fn process_order_runner_change(
        market_id: &str,
        runner_change: &OrderRunnerChange,
        context: &OcmProcessingContext<'_>,
    ) {
        let handicap = runner_change.hc.unwrap_or(Decimal::ZERO);
        let instrument_id = make_instrument_id(market_id, runner_change.id, handicap);

        for order in runner_change.uo.as_deref().unwrap_or_default() {
            let has_customer_ref = order
                .rfo
                .as_deref()
                .is_some_and(|customer_ref| !customer_ref.is_empty());

            if context.ignore_external_orders && !has_customer_ref {
                continue;
            }

            let processed = Self::process_unmatched_order(
                order,
                instrument_id,
                context.account_id,
                context.currency,
                context.emitter,
                context.ocm_state,
                context.ts_event,
                context.ts_init,
            );

            if processed
                && order.sv.is_some_and(|size| size > Decimal::ZERO)
                && let Some(tx) = context.account_refresh_tx
            {
                let _ = tx.send(());
            }

            Self::publish_legacy_order_voided(order, instrument_id, context);
        }
    }

    fn publish_legacy_order_voided(
        order: &UnmatchedOrder,
        instrument_id: InstrumentId,
        context: &OcmProcessingContext<'_>,
    ) {
        if order.status != StreamingOrderStatus::ExecutionComplete {
            return;
        }

        let Some(size_voided) = order.sv.filter(|size| *size > Decimal::ZERO) else {
            return;
        };

        let side = match order.side {
            StreamingSide::Back => "BACK",
            StreamingSide::Lay => "LAY",
        };

        let voided = BetfairOrderVoided::new(
            instrument_id,
            order.rfo.as_deref().unwrap_or("").to_string(),
            order.id.clone(),
            size_voided,
            order.p,
            order.s,
            side.to_string(),
            order.avp,
            order.sm,
            String::new(),
            context.ts_event,
            context.ts_init,
        );

        log::debug!(
            "Order voided: bet_id={}, size_voided={size_voided}",
            order.id
        );

        let custom = custom_data_with_instrument(Arc::new(voided), instrument_id);

        if let Err(e) = context
            .data_sender
            .send(DataEvent::Data(Data::Custom(custom)))
        {
            log::warn!("Failed to send voided event: {e}");
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn process_unmatched_order(
        uo: &UnmatchedOrder,
        instrument_id: InstrumentId,
        account_id: AccountId,
        currency: Currency,
        emitter: &ExecutionEventEmitter,
        ocm_state: &Arc<Mutex<OcmState>>,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) -> bool {
        let context = UnmatchedOrderContext {
            order: uo,
            instrument_id,
            account_id,
            currency,
            emitter,
            ts_event,
            ts_init,
        };
        let mut report =
            match parse_order_status_report(uo, instrument_id, account_id, ts_event, ts_init) {
                Ok(report) => report,
                Err(e) => {
                    log::warn!("Failed to parse order status report for {instrument_id}: {e}");
                    return false;
                }
            };

        let mut state = ocm_state.lock();

        if state.is_redundant_terminal_update(uo) {
            return false;
        }

        let owner = state.resolve_order_owner(uo.rfo.as_deref(), &uo.id);
        let resolved_client_order_id = owner.and_then(CustomerOrderRefResolution::client_order_id);

        // Ambiguity clears the parser-derived client ID so routing falls back to Bet ID
        if owner.is_some() {
            report.client_order_id = resolved_client_order_id;
        }

        let cancel_action = resolve_cancel_action(&state, uo, resolved_client_order_id.as_ref());

        if cancel_action == CancelAction::Suppress {
            log::debug!(
                "Suppressing cancel for bet_id={} (pending replace or already replaced)",
                uo.id,
            );

            if let Some(client_order_id) = resolved_client_order_id {
                state.retain_terminal_order(client_order_id, &uo.id);
            }
        }

        // Tracked orders take the direct-event path, not reports (routing contract,
        // developer_guide/adapters.md): direct terminal events stay authoritative instead
        // of being deferred by reconciliation while the order is locally `PendingCancel`.
        let tracked = resolved_client_order_id.and_then(|client_oid| {
            state
                .order_strategy_id(&client_oid)
                .map(|strategy_id| (client_oid, strategy_id))
        });

        if cancel_action == CancelAction::Suppress && tracked.is_none() {
            return false;
        }

        if let Some((client_order_id, strategy_id)) = tracked
            && let Some((total_quantity, _)) =
                state.promote_pending_replace(&client_order_id, &uo.id, report.quantity)
        {
            let updated = OrderUpdated::new(
                context.emitter.trader_id(),
                strategy_id,
                context.instrument_id,
                client_order_id,
                total_quantity,
                UUID4::new(),
                report.ts_last,
                context.ts_init,
                false,
                Some(report.venue_order_id),
                Some(context.account_id),
                report.price,
                None,
                None,
                false,
                None,
            );
            context
                .emitter
                .send_order_event(OrderEventAny::Updated(updated));
        }

        if let Some((client_order_id, strategy_id, quantity)) =
            Self::resolve_pending_reduction_from_stream(&mut state, tracked, uo)
        {
            let updated = OrderUpdated::new(
                context.emitter.trader_id(),
                strategy_id,
                context.instrument_id,
                client_order_id,
                quantity,
                UUID4::new(),
                report.ts_last,
                context.ts_init,
                false,
                Some(report.venue_order_id),
                Some(context.account_id),
                None,
                None,
                None,
                false,
                None,
            );
            context
                .emitter
                .send_order_event(OrderEventAny::Updated(updated));
        }

        let (fill, fill_voids, price_restatement) = Self::derive_fill_changes(&context, &mut state);

        if report.order_status == OrderStatus::Canceled
            && let Some(reason) = report.cancel_reason.as_deref()
        {
            log::debug!(
                "Betfair order {} ({}) canceled: reason={}, matched={}, canceled={}, lapsed={}, voided={}",
                report
                    .client_order_id
                    .unwrap_or_else(|| ClientOrderId::from(uo.id.as_str())),
                uo.id,
                reason,
                uo.sm.unwrap_or(Decimal::ZERO),
                uo.sc.unwrap_or(Decimal::ZERO),
                uo.sl.unwrap_or(Decimal::ZERO),
                uo.sv.unwrap_or(Decimal::ZERO),
            );
        }

        let emitted = if let Some((client_order_id, strategy_id)) = tracked {
            Self::emit_tracked_order_events(
                &context,
                &mut state,
                &report,
                client_order_id,
                strategy_id,
                fill,
                fill_voids,
                cancel_action,
                price_restatement,
            )
        } else {
            Self::emit_untracked_order_reports(
                &context,
                &mut state.fill_tracker,
                report,
                fill,
                price_restatement,
            );
            true
        };

        if !emitted {
            return false;
        }

        if uo.status == StreamingOrderStatus::ExecutionComplete
            && !is_resting_sp_bet(uo)
            && cancel_action != CancelAction::Suppress
        {
            if let Some(client_order_id) =
                resolved_client_order_id.or_else(|| state.client_order_id_by_venue_order_id(&uo.id))
            {
                state.retain_terminal_order(client_order_id, &uo.id);
            } else {
                state.mark_terminal_order(uo.id.clone());
            }
            state.clear_canceled_replace(&uo.id);
        }

        true
    }

    fn resolve_pending_reduction_from_stream(
        state: &mut OcmState,
        tracked: Option<(ClientOrderId, StrategyId)>,
        order: &UnmatchedOrder,
    ) -> Option<(ClientOrderId, StrategyId, Quantity)> {
        let (client_order_id, strategy_id) = tracked?;
        let active_quantity = parse_betfair_quantity(
            stream_active_quantity(order)?.as_decimal()
                + state.replaced_matched_quantity(&client_order_id)
                + state.replaced_voided_quantity(&client_order_id),
        )
        .ok()?;

        let quantity =
            state.confirm_pending_reduction(&client_order_id, &order.id, active_quantity)?;
        Some((client_order_id, strategy_id, quantity))
    }

    fn derive_fill_changes(
        context: &UnmatchedOrderContext<'_>,
        state: &mut OcmState,
    ) -> (Option<FillReport>, Vec<FillVoidAllocation>, bool) {
        let order = context.order;
        let price_restatement = state.fill_tracker.has_unseen_price_restatement(order);
        let has_applied_fill_lots = state.fill_tracker.has_fill_lots(&order.id);
        let size_matched = order.sm.unwrap_or(Decimal::ZERO);
        let size_voided = order.sv.unwrap_or(Decimal::ZERO);
        let gross_matched = size_matched + size_voided;
        let mut cumulative = order.clone();

        cumulative.sm = Some(if has_applied_fill_lots {
            gross_matched
        } else {
            size_matched
        });

        let fill = state.fill_tracker.maybe_fill_report(
            &cumulative,
            order.s,
            context.instrument_id,
            context.account_id,
            context.currency,
            context.ts_event,
            context.ts_init,
        );

        if has_applied_fill_lots {
            return (
                fill,
                state.fill_tracker.maybe_fill_voids(order),
                price_restatement,
            );
        }

        // A first-seen snapshot has no proof that Nautilus applied the voided portion.
        // Only anchor gross lifecycle quantity after emitting a surviving fill lot.
        if fill.is_some() {
            state.fill_tracker.sync_order(
                &order.id,
                gross_matched,
                order.avp.unwrap_or(Decimal::ZERO),
            );
        }
        state.fill_tracker.sync_voided_qty(&order.id, size_voided);
        (fill, Vec::new(), price_restatement)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "tracked OCM routing needs resolved order, fill, and replace state"
    )]
    fn emit_tracked_order_events(
        context: &UnmatchedOrderContext<'_>,
        state: &mut OcmState,
        report: &OrderStatusReport,
        client_order_id: ClientOrderId,
        strategy_id: StrategyId,
        fill: Option<FillReport>,
        fill_voids: Vec<FillVoidAllocation>,
        cancel_action: CancelAction,
        price_restatement: bool,
    ) -> bool {
        if state.claim_acceptance(client_order_id, report.venue_order_id) {
            let accepted = OrderAccepted::new(
                context.emitter.trader_id(),
                strategy_id,
                context.instrument_id,
                client_order_id,
                report.venue_order_id,
                context.account_id,
                UUID4::new(),
                report.ts_accepted,
                context.ts_init,
                false,
                None,
            );
            context
                .emitter
                .send_order_event(OrderEventAny::Accepted(accepted));
        }

        let has_fill = fill.is_some() && !price_restatement;

        let causation_id = fill.map(|fill_report| {
            Self::emit_tracked_fill(context, report, client_order_id, strategy_id, &fill_report)
        });

        let should_reclose = cancel_action.should_reclose_after_fill(
            report.order_status,
            has_fill,
            state.is_canceled_replace(&context.order.id),
        );

        let reclose_before_void = should_reclose
            && !fill_voids.is_empty()
            && report.order_status == OrderStatus::Canceled;

        if reclose_before_void {
            Self::emit_tracked_cancel(context, report, client_order_id, strategy_id);
        }

        if !Self::emit_fill_voids(
            context,
            report,
            client_order_id,
            strategy_id,
            fill_voids,
            causation_id,
        ) {
            return false;
        }

        let emit_cancel = match cancel_action {
            CancelAction::Emit => report.order_status == OrderStatus::Canceled,
            CancelAction::Suppress => false,
            CancelAction::RecloseAfterFill => should_reclose && !reclose_before_void,
        };

        if emit_cancel {
            Self::emit_tracked_cancel(context, report, client_order_id, strategy_id);
        }

        true
    }

    fn emit_tracked_cancel(
        context: &UnmatchedOrderContext<'_>,
        report: &OrderStatusReport,
        client_order_id: ClientOrderId,
        strategy_id: StrategyId,
    ) {
        let canceled = OrderCanceled::new(
            context.emitter.trader_id(),
            strategy_id,
            context.instrument_id,
            client_order_id,
            UUID4::new(),
            report.ts_last,
            context.ts_init,
            false,
            Some(report.venue_order_id),
            Some(context.account_id),
            report.cancel_reason.as_deref().map(Ustr::from),
            None,
        );
        context
            .emitter
            .send_order_event(OrderEventAny::Canceled(canceled));
    }

    fn emit_tracked_fill(
        context: &UnmatchedOrderContext<'_>,
        report: &OrderStatusReport,
        client_order_id: ClientOrderId,
        strategy_id: StrategyId,
        fill_report: &FillReport,
    ) -> UUID4 {
        log::debug!(
            "Fill: bet_id={}, last_qty={}, last_px={}",
            context.order.id,
            fill_report.last_qty,
            fill_report.last_px,
        );
        let filled = OrderFilled::new(
            context.emitter.trader_id(),
            strategy_id,
            context.instrument_id,
            client_order_id,
            fill_report.venue_order_id,
            context.account_id,
            fill_report.trade_id,
            fill_report.order_side,
            report.order_type,
            fill_report.last_qty,
            fill_report.last_px,
            context.currency,
            fill_report.liquidity_side,
            UUID4::new(),
            fill_report.ts_event,
            context.ts_init,
            false,
            fill_report.venue_position_id,
            Some(fill_report.commission),
            None,
            None,
        );
        let event_id = filled.event_id;
        context
            .emitter
            .send_order_event(OrderEventAny::Filled(filled));
        event_id
    }

    fn emit_fill_voids(
        context: &UnmatchedOrderContext<'_>,
        report: &OrderStatusReport,
        client_order_id: ClientOrderId,
        strategy_id: StrategyId,
        fill_voids: Vec<FillVoidAllocation>,
        mut causation_id: Option<UUID4>,
    ) -> bool {
        if fill_voids.is_empty() {
            return Self::emit_terminal_fill_void(
                context,
                report,
                client_order_id,
                strategy_id,
                causation_id,
            );
        }

        for allocation in fill_voids {
            let correction_id = Ustr::from(&format!(
                "{}-sv-{}-{}",
                context.order.id,
                context.order.sv.unwrap_or(Decimal::ZERO).normalize(),
                allocation.trade_id,
            ));

            let fill_voided = OrderFillVoided::new(
                context.emitter.trader_id(),
                strategy_id,
                context.instrument_id,
                client_order_id,
                report.venue_order_id,
                context.account_id,
                correction_id,
                allocation.trade_id,
                allocation.voided_qty,
                None,
                OrderSide::from(context.order.side),
                report.order_type,
                allocation.last_px,
                context.currency,
                LiquiditySide::NoLiquiditySide,
                None,
                context.order.rc.as_deref().map(Ustr::from),
                None,
                UUID4::new(),
                report.ts_last,
                context.ts_init,
                false,
                false,
                causation_id,
            );

            causation_id = Some(fill_voided.event_id);
            context
                .emitter
                .send_order_event(OrderEventAny::FillVoided(fill_voided));
        }

        true
    }

    fn emit_terminal_fill_void(
        context: &UnmatchedOrderContext<'_>,
        report: &OrderStatusReport,
        client_order_id: ClientOrderId,
        strategy_id: StrategyId,
        causation_id: Option<UUID4>,
    ) -> bool {
        if report.order_status != OrderStatus::Voided {
            return true;
        }
        let order = context.order;
        let Ok(voided_qty) = parse_betfair_quantity(order.sv.unwrap_or(Decimal::ZERO)) else {
            log::warn!("Cannot parse voided quantity for bet_id={}", order.id);
            return false;
        };
        let Ok(last_px) = parse_betfair_price(order.avp.unwrap_or(order.p)) else {
            log::warn!("Cannot parse voided price for bet_id={}", order.id);
            return false;
        };

        let voided = OrderFillVoided::new(
            context.emitter.trader_id(),
            strategy_id,
            context.instrument_id,
            client_order_id,
            report.venue_order_id,
            context.account_id,
            Ustr::from(&format!("{}-sv", order.id)),
            TradeId::new(format!("VOID-{}", order.id)),
            voided_qty,
            None,
            OrderSide::from(order.side),
            report.order_type,
            last_px,
            context.currency,
            LiquiditySide::NoLiquiditySide,
            None,
            order.rc.as_deref().map(Ustr::from),
            None,
            UUID4::new(),
            report.ts_last,
            context.ts_init,
            false,
            false,
            causation_id,
        );

        context
            .emitter
            .send_order_event(OrderEventAny::FillVoided(voided));
        true
    }

    fn emit_untracked_order_reports(
        context: &UnmatchedOrderContext<'_>,
        fill_tracker: &mut FillTracker,
        report: OrderStatusReport,
        fill: Option<FillReport>,
        price_restatement: bool,
    ) {
        if let Some(mut fill_report) = fill {
            fill_report.client_order_id = report.client_order_id;
            if !price_restatement {
                fill_tracker.record_untracked_fill(&context.order.id, &fill_report);
            }

            log::debug!(
                "Fill: bet_id={}, last_qty={}, last_px={}",
                context.order.id,
                fill_report.last_qty,
                fill_report.last_px,
            );
            context
                .emitter
                .send_order_with_fills(report, vec![fill_report]);
        } else {
            context.emitter.send_order_status_report(report);
        }
    }
}

#[async_trait(?Send)]
impl ExecutionClient for BetfairExecutionClient {
    fn is_connected(&self) -> bool {
        let connected = self.core.session_established()
            && !self.reconciliation_gate.is_halted()
            && self
                .stream_client
                .as_ref()
                .is_some_and(|client| client.is_order_ready());

        if !connected {
            return false;
        }

        // Drain any OCMs the network handler buffered during reconnect
        self.process_pending_resync();
        true
    }

    fn client_id(&self) -> ClientId {
        self.core.client_id
    }

    fn account_id(&self) -> AccountId {
        self.core.account_id
    }

    fn venue(&self) -> Venue {
        *BETFAIR_VENUE
    }

    fn oms_type(&self) -> OmsType {
        self.core.oms_type
    }

    fn get_account(&self) -> Option<AccountAny> {
        self.core.cache().account_owned(&self.core.account_id)
    }

    fn provides_bulk_position_coverage(&self, _instrument_id: InstrumentId) -> bool {
        false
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
        if self.core.is_started() {
            return Ok(());
        }

        let sender = get_exec_event_sender();
        self.emitter.set_sender(sender);
        self.core.set_started();

        log::info!(
            "Started: client_id={}, account_id={}",
            self.core.client_id,
            self.core.account_id,
        );
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        if self.core.is_stopped() {
            return Ok(());
        }

        self.core.set_stopped();
        self.core.clear_session_established();
        self.abort_session_tasks();
        self.abort_pending_tasks();

        if let Some(control) = &self.socket_control {
            control.deregister();
        }

        if let Some(client) = self.stream_client.as_ref() {
            client.begin_shutdown();
        }

        self.clear_resync_state();
        log::info!("Stopped: client_id={}", self.core.client_id);
        Ok(())
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        if self.core.session_established()
            && self.session_tasks.is_open()
            && self.pending_tasks.is_open()
        {
            return Ok(());
        }

        if !self.session_tasks.is_open() || !self.pending_tasks.is_open() {
            self.teardown_partial_connect().await?;
            self.session_tasks
                .start_generation()
                .map_err(|e| anyhow::anyhow!("Failed to start Betfair session generation: {e}"))?;
            self.pending_tasks
                .start_generation()
                .map_err(|e| anyhow::anyhow!("Failed to start Betfair task generation: {e}"))?;
        }

        let http_cancellation = self.http_client.cancellation_token();
        let setup_guard =
            TaskGroupGuard::new(&[&self.session_tasks, &self.pending_tasks], move || {
                http_cancellation.cancel();
            });

        register_betfair_custom_data();

        let session_token_result = async {
            self.http_client
                .connect()
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;

            let funds: AccountFundsResponse = self
                .http_client
                .send_accounts(METHOD_GET_ACCOUNT_FUNDS, serde_json::json!({}))
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;

            let ts_init = self.clock.get_time_ns();
            let account_state = parse_account_state(
                &funds,
                self.core.account_id,
                self.currency,
                ts_init,
                ts_init,
            )?;
            self.emitter.send_account_state(account_state);

            self.http_client
                .session_token()
                .await
                .ok_or_else(|| anyhow::anyhow!("No session token after login"))
        }
        .await;
        let session_token = match session_token_result {
            Ok(session_token) => session_token,
            Err(e) => {
                if let Err(teardown_error) = self.teardown_partial_connect().await {
                    return Err(e.context(format!(
                        "Betfair execution startup teardown failed: {teardown_error}"
                    )));
                }
                return Err(e);
            }
        };

        // Sync OCM state from cached orders before stream connects
        self.sync_ocm_state_from_cache();

        let market_ids_filter = self
            .config
            .stream_market_ids_filter
            .as_ref()
            .map(|ids| ids.iter().cloned().collect::<ahash::AHashSet<String>>());

        let (reconnect_tx, mut reconnect_rx) = tokio::sync::mpsc::unbounded_channel();
        let queued_generation = Arc::new(AtomicU64::new(0));
        let (account_refresh_tx, mut account_refresh_rx) = tokio::sync::mpsc::unbounded_channel();
        self.account_refresh_tx = Some(account_refresh_tx.clone());

        let handler = Self::create_ocm_handler(
            self.emitter.clone(),
            self.core.account_id,
            self.currency,
            Arc::clone(&self.ocm_state),
            get_data_event_sender(),
            market_ids_filter,
            self.config.ignore_external_orders,
            reconnect_tx,
            queued_generation,
            Arc::clone(&self.pending_resync),
            Arc::clone(&self.reconciliation_gate),
            Arc::clone(&self.replay_buffer),
            account_refresh_tx,
            self.clock,
        );

        let transport_gate = Arc::clone(&self.reconciliation_gate);
        let transport_pending_resync = Arc::clone(&self.pending_resync);
        let transport_was_connected = Arc::new(AtomicBool::new(false));
        let halt_on_disconnect = move |state| match state {
            SocketState::Connected => {
                transport_was_connected.store(true, Ordering::Release);
            }
            SocketState::Disconnected => {
                if transport_was_connected.swap(false, Ordering::AcqRel) {
                    transport_gate.halt();
                    transport_pending_resync.store(true, Ordering::Release);
                }
            }
        };
        let state_sink = match self.socket_control.as_ref() {
            Some(control) => control.sink_with(halt_on_disconnect),
            None => SocketStateSink::new(halt_on_disconnect),
        };

        let stream_client_result = BetfairStreamClient::connect_with_state_sink(
            &self.credential,
            session_token,
            handler,
            self.stream_config.clone(),
            HeartbeatTimeoutSource::Server,
            Some(state_sink),
        )
        .await;
        let stream_client = match stream_client_result {
            Ok(stream_client) => stream_client,
            Err(e) => {
                let e = anyhow::Error::new(e);
                if let Err(teardown_error) = self.teardown_partial_connect().await {
                    return Err(e.context(format!(
                        "Betfair execution startup teardown failed: {teardown_error}"
                    )));
                }
                return Err(e);
            }
        };

        let stream_client = Arc::new(stream_client);

        if let Err(e) = stream_client.subscribe_orders(None, None).await {
            if let Err(close_error) = stream_client.close().await {
                log::warn!(
                    "Failed to close Betfair order stream after subscribe failure: {close_error}"
                );
            }
            let e = anyhow::Error::new(e);
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "Betfair execution startup teardown failed: {teardown_error}"
                )));
            }
            return Err(e);
        }

        self.stream_client = Some(Arc::clone(&stream_client));
        setup_guard.disarm();
        let http_cancellation = self.http_client.cancellation_token();
        let shutdown_stream = Arc::clone(&stream_client);
        let stream_guard =
            TaskGroupGuard::new(&[&self.session_tasks, &self.pending_tasks], move || {
                http_cancellation.cancel();
                shutdown_stream.begin_shutdown();
            });

        let session_result = async {

        // Spawn periodic keep-alive to prevent session expiry
        let keep_alive_client = Arc::clone(&self.http_client);
        let keep_alive_stream = Arc::clone(&stream_client);
        let keep_alive_app_key = self.credential.app_key().to_string();

        self.session_tasks.spawn(async move {
            const KEEP_ALIVE_INTERVAL_SECS: u64 = 36_000;
            let interval = tokio::time::Duration::from_secs(KEEP_ALIVE_INTERVAL_SECS);
            loop {
                tokio::time::sleep(interval).await;

                let (_, session_replaced) = match keep_alive_client.keep_alive_with_token().await {
                    Ok(token) => (token, false),
                    Err(ref e) if e.is_login_failed() => {
                        log::warn!("Betfair execution session expired, attempting re-login: {e}");

                        match keep_alive_client.reconnect_with_token().await {
                            Ok(token) => (token, true),
                            Err(e) => {
                                log::warn!("Betfair execution re-login failed: {e}");
                                continue;
                            }
                        }
                    }
                    Err(e) => {
                        log::warn!("Betfair execution keep-alive failed (transient): {e}");
                        continue;
                    }
                };
                apply_stream_session_refresh(
                    keep_alive_client.as_ref(),
                    Some(&keep_alive_stream),
                    &keep_alive_app_key,
                    SessionRefresh {
                        refreshed: true,
                        replaced: session_replaced,
                    },
                )
                .await;
                log::debug!("Betfair execution session keep-alive sent");
            }
        })?;

        let acct_client = Arc::clone(&self.http_client);
        let acct_emitter = self.emitter.clone();
        let acct_id = self.core.account_id;
        let acct_currency = self.currency;
        let acct_clock = self.clock;
        let periodic_interval = (self.config.calculate_account_state
            && self.config.request_account_state_secs > 0)
            .then(|| tokio::time::Duration::from_secs(self.config.request_account_state_secs));

        self.session_tasks.spawn(async move {
            loop {
                let should_refresh = if let Some(interval) = periodic_interval {
                    tokio::select! {
                        request = account_refresh_rx.recv() => request.is_some(),
                        () = tokio::time::sleep(interval) => true,
                    }
                } else {
                    account_refresh_rx.recv().await.is_some()
                };

                if !should_refresh {
                    return;
                }

                while account_refresh_rx.try_recv().is_ok() {}

                match acct_client
                    .send_accounts::<AccountFundsResponse, _>(
                        METHOD_GET_ACCOUNT_FUNDS,
                        serde_json::json!({}),
                    )
                    .await
                {
                    Ok(funds) => {
                        let ts_init = acct_clock.get_time_ns();

                        match parse_account_state(&funds, acct_id, acct_currency, ts_init, ts_init)
                        {
                            Ok(state) => acct_emitter.send_account_state(state),
                            Err(e) => log::warn!("Failed to parse account state: {e}"),
                        }
                    }
                    Err(e) => log::warn!("Failed to fetch account state: {e}"),
                }
            }
        })?;

        let reconnect_http = Arc::clone(&self.http_client);
        let reconnect_stream = Arc::clone(&stream_client);
        let reconnect_emitter = self.emitter.clone();
        let reconnect_app_key = self.credential.app_key().to_string();
        let reconnect_clock = self.clock;
        let reconnect_client_id = self.core.client_id;
        let reconnect_acct_id = self.core.account_id;
        let reconnect_currency = self.currency;
        let reconnect_market_ids = self.reconcile_market_ids();
        let reconnect_lookback_mins = self.config.stream_gap_recovery_lookback_mins;
        let reconnect_ocm_state = Arc::clone(&self.ocm_state);
        let reconnect_gate = Arc::clone(&self.reconciliation_gate);

        self.session_tasks.spawn(async move {
            const RECOVERY_ATTEMPTS: usize = 4;

            while let Some(generation) = reconnect_rx.recv().await {
                log::info!("Handling execution stream reconnection");
                let mut state_rx = reconnect_gate.subscribe();

                for attempt in 0..RECOVERY_ATTEMPTS {
                    if !reconnect_gate.is_current(generation) {
                        break;
                    }

                    let recovery = tokio::select! {
                        result = attempt_post_reconnect_recovery(
                        &reconnect_http,
                        &reconnect_stream,
                        &reconnect_app_key,
                        reconnect_client_id,
                        reconnect_acct_id,
                        reconnect_currency,
                        reconnect_clock,
                        reconnect_market_ids.clone(),
                        reconnect_lookback_mins,
                        &reconnect_ocm_state,
                        ) => Some(result),
                        () = wait_for_generation_change(&mut state_rx, generation) => None,
                    };
                    let Some(recovery) = recovery else {
                        break;
                    };

                    match recovery {
                        Ok(recovery) => {
                            let committed = commit_post_reconnect_mass_status(
                                &reconnect_gate,
                                generation,
                                &reconnect_ocm_state,
                                &reconnect_emitter,
                                recovery,
                            );

                            match committed {
                                Ok(Some((order_count, fill_count, account_state))) => {
                                    if let Some(account_state) = account_state {
                                        reconnect_emitter.send_account_state(account_state);
                                    }
                                    log::info!(
                                        "Post-reconnect reconciliation submitted: \
                                        orders={order_count}, fills={fill_count}",
                                    );
                                }
                                Ok(None) => log::info!(
                                    "A newer execution stream reconnect remains unreconciled",
                                ),
                                Err(e) => log::warn!(
                                    "Post-reconnect reconciliation publication failed: {e}",
                                ),
                            }
                            break;
                        }
                        Err(e) => {
                            let attempt_number = attempt + 1;
                            log::warn!(
                                "Post-reconnect reconciliation attempt \
                                 {attempt_number}/{RECOVERY_ATTEMPTS} failed: {e}",
                            );

                            if attempt_number == RECOVERY_ATTEMPTS {
                                log::warn!(
                                    "Post-reconnect reconciliation exhausted retries; \
                                     submissions remain halted",
                                );
                                break;
                            }

                            let delay_ms = 250_u64.saturating_mul(1_u64 << attempt);
                            tokio::select! {
                                () = tokio::time::sleep(tokio::time::Duration::from_millis(delay_ms)) => {}
                                () = wait_for_generation_change(&mut state_rx, generation) => break,
                            }
                        }
                    }
                }
            }
        })?;

        Ok::<(), anyhow::Error>(())
        }
        .await;

        if let Err(e) = session_result {
            if let Err(teardown_error) = self.teardown_partial_connect().await {
                return Err(e.context(format!(
                    "Betfair execution startup teardown failed: {teardown_error}"
                )));
            }
            return Err(e);
        }

        if let Some(control) = &self.socket_control {
            let reconnect_stream = Arc::clone(&stream_client);
            control.register(move || reconnect_stream.request_reconnect_outcome());
        }

        self.core.set_session_established();
        stream_guard.disarm();

        log::info!("Connected: client_id={}", self.core.client_id);
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.teardown_partial_connect().await?;

        log::info!("Disconnected: client_id={}", self.core.client_id);
        Ok(())
    }

    fn query_order(&self, cmd: QueryOrder) -> anyhow::Result<()> {
        self.process_pending_resync();

        let http_client = Arc::clone(&self.http_client);
        let emitter = self.emitter.clone();
        let account_id = self.core.account_id;
        let ocm_state = Arc::clone(&self.ocm_state);
        let clock = self.clock;
        let client_order_id = cmd.client_order_id;
        let venue_order_id = cmd.venue_order_id;
        let instrument_id = cmd.instrument_id;
        let stream_client = self.stream_client.as_ref().map(Arc::clone);
        let app_key = self.credential.app_key().to_string();

        self.spawn_task("query_order", async move {
            let mut session_refresh = SessionRefresh::default();
            let stream_session = StreamSession {
                client: stream_client.as_ref(),
                app_key: &app_key,
            };
            let mut candidates: Vec<CurrentOrderSummary> = Vec::new();
            let mut seen_bet_ids: AHashSet<String> = AHashSet::new();

            // Customer_order_ref lookup: Betfair reuses the ref across a
            // replace (old bet cancelled + new bet live), so this returns the
            // live replacement even when the cached bet_id is stale.
            let rfo = make_customer_order_ref(client_order_id.as_str());
            let rfo_params = list_current_orders_filter_ref(rfo);

            match list_current_orders_with_retry(
                &http_client,
                &rfo_params,
                stream_session,
                &mut session_refresh,
            )
            .await
            {
                Ok(r) => extend_unique(&mut candidates, &mut seen_bet_ids, r.current_orders),
                Err(e) => log::warn!("Betfair query_order ref lookup failed: {e}"),
            }

            // Always also query by bet_id when known. This rescues
            // pre-existing orders without a recognizable ref and orders whose
            // ref-based results came back as foreign-market collisions only.
            if let Some(ref bet_id) = venue_order_id {
                let params = list_current_orders_filter_bet_id(bet_id.to_string());

                match list_current_orders_with_retry(
                    &http_client,
                    &params,
                    stream_session,
                    &mut session_refresh,
                )
                .await
                {
                    Ok(r) => extend_unique(&mut candidates, &mut seen_bet_ids, r.current_orders),
                    Err(e) => log::warn!("Betfair query_order bet_id lookup failed: {e}"),
                }
            }

            {
                let mut state = ocm_state.lock();
                candidates.retain(|candidate| {
                    state
                        .client_order_id_by_venue_order_id(&candidate.bet_id)
                        .is_none_or(|owner| owner == client_order_id)
                });

                let order = if candidates.is_empty() {
                    log::warn!(
                        "Betfair query_order found no order for client_order_id={client_order_id}, venue_order_id={venue_order_id:?}",
                    );
                    None
                } else {
                    select_order_for_query(
                        &candidates,
                        instrument_id,
                        client_order_id,
                        venue_order_id,
                    )
                };

                if let Some(order) = order {
                    let ts_init = clock.get_time_ns();
                    match parse_current_order_report(order, account_id, ts_init) {
                        Ok(mut report) => {
                            let update = resolve_query_order_report(
                                order,
                                &mut report,
                                client_order_id,
                                &mut state,
                                &emitter,
                            );

                            let replaced_fills =
                                replaced_leg_fills_from_candidates(&candidates, order, &state);
                            let reduced_quantity = state.reduced_quantity(&order.bet_id);
                            if let Some(quantity) = reduced_quantity {
                                report.quantity = quantity;
                            } else if let Some(OrderEventAny::Updated(updated)) = &update {
                                report.quantity = updated.quantity;
                            }

                            replaced_fills.fold(
                                &mut report,
                                reduced_quantity.is_some() || update.is_some(),
                            );

                            drop(state);

                            if let Some(update) = update {
                                emitter.send_order_event(update);
                            }

                            emitter.send_order_status_report(report);
                        }
                        Err(e) => {
                            log::warn!("Failed to parse order report for {}: {e}", order.bet_id);
                        }
                    }
                }
            }

            apply_stream_session_refresh(
                http_client.as_ref(),
                stream_client.as_ref(),
                &app_key,
                session_refresh,
            )
            .await;
            Ok(())
        });

        Ok(())
    }

    async fn generate_mass_status(
        &self,
        lookback_mins: Option<u64>,
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        self.process_pending_resync();

        log::info!("Generating ExecutionMassStatus (lookback_mins={lookback_mins:?})");

        let ts_now = self.clock.get_time_ns();
        let start = lookback_mins
            .map(DurationNanos::try_from_mins)
            .transpose()?
            .map(|lookback| ts_now.saturating_sub(lookback));

        let mut session_refresh = SessionRefresh::default();

        let fetched = fetch_order_status_reports_snapshot_http(
            &self.http_client,
            self.core.account_id,
            ts_now,
            self.reconcile_market_ids(),
            false,
            &self.ocm_state,
            StreamSession {
                client: self.stream_client.as_ref(),
                app_key: self.credential.app_key(),
            },
            &mut session_refresh,
        )
        .await;

        apply_stream_session_refresh(
            self.http_client.as_ref(),
            self.stream_client.as_ref(),
            self.credential.app_key(),
            session_refresh,
        )
        .await;

        let mut fetched = fetched?;
        assign_report_owners(&mut fetched.reports, &self.ocm_state.lock());

        let mut snapshot = MassStatusSnapshot {
            client_id: self.core.client_id,
            account_id: self.core.account_id,
            currency: self.currency,
            ts_init: ts_now,
            order_reports: fetched.reports,
            active_quantities: fetched.active_quantities,
            voided_quantities: fetched.voided_quantities,
            fill_orders: fetched.orders,
            account_state: None,
        };

        let mut state = self.ocm_state.lock();
        let mut staged_state = state.clone();
        let queued_fills =
            snapshot.reconcile_queued_untracked_fills(&staged_state, &self.core.cache())?;
        retain_snapshot_fill_orders(&mut snapshot.fill_orders, start, None)?;
        let (mass_status, updates) =
            snapshot.build_with_fills(&mut staged_state, &self.emitter, queued_fills)?;

        log::info!(
            "Received {} OrderStatusReports",
            mass_status.order_reports().len()
        );
        log::info!(
            "Received {} FillReports",
            mass_status
                .fill_reports()
                .values()
                .map(Vec::len)
                .sum::<usize>(),
        );

        for update in updates {
            self.emitter.try_send_order_event(update)?;
        }

        // No await after commit: cancellation must not consume undelivered fills
        *state = staged_state;
        Ok(Some(mass_status))
    }

    fn generate_order_status_reports_task(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> Option<ExecutionReportTask<Vec<OrderStatusReport>>> {
        self.process_pending_resync();

        let http_client = Arc::clone(&self.http_client);
        let stream_client = self.stream_client.clone();
        let app_key = self.credential.app_key().to_string();
        let account_id = self.core.account_id;
        let ts_init = self.clock.get_time_ns();
        let market_ids = self.reconcile_market_ids();
        let collection_state = Arc::clone(&self.ocm_state);
        let state = Arc::clone(&self.ocm_state);
        let emitter = self.emitter.clone();
        let command = cmd.clone();
        let filter = cmd.clone();

        Some(ExecutionReportTask::new(
            async move {
                let mut session_refresh = SessionRefresh::default();

                let result = collect_order_status_reports_http(
                    &http_client,
                    account_id,
                    ts_init,
                    market_ids,
                    Some(&command),
                    &collection_state,
                    StreamSession {
                        client: stream_client.as_ref(),
                        app_key: &app_key,
                    },
                    &mut session_refresh,
                )
                .await;

                apply_stream_session_refresh(
                    &http_client,
                    stream_client.as_ref(),
                    &app_key,
                    session_refresh,
                )
                .await;
                result
            },
            move |fetched| {
                let reports = finish_order_status_reports(
                    fetched,
                    Some(&filter),
                    &state,
                    Some(&emitter),
                    true,
                );
                log::debug!("Generated {} order status reports", reports.len());
                Ok(reports)
            },
        ))
    }

    fn generate_fill_reports_task(
        &self,
        cmd: &GenerateFillReports,
    ) -> Option<ExecutionReportTask<Vec<FillReport>>> {
        self.process_pending_resync();

        let http_client = Arc::clone(&self.http_client);
        let stream_client = self.stream_client.clone();
        let app_key = self.credential.app_key().to_string();
        let account_id = self.core.account_id;
        let currency = self.currency;
        let ts_init = self.clock.get_time_ns();
        let market_ids = self.reconcile_market_ids();
        let state = Arc::clone(&self.ocm_state);
        let command = cmd.clone();

        Some(ExecutionReportTask::new(
            async move {
                let date_range = fill_report_date_range(&command);
                let mut session_refresh = SessionRefresh::default();

                let result = fetch_fill_orders_http(
                    &http_client,
                    market_ids,
                    date_range,
                    StreamSession {
                        client: stream_client.as_ref(),
                        app_key: &app_key,
                    },
                    &mut session_refresh,
                )
                .await;

                apply_stream_session_refresh(
                    &http_client,
                    stream_client.as_ref(),
                    &app_key,
                    session_refresh,
                )
                .await;
                let mut orders = result?;
                retain_fill_orders(&mut orders, &command);
                Ok(orders)
            },
            move |orders| {
                let reports = finish_fill_reports(&orders, &state, account_id, currency, ts_init)?;
                log::debug!("Generated {} fill reports", reports.len());
                Ok(reports)
            },
        ))
    }

    async fn generate_order_status_report(
        &self,
        _cmd: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        anyhow::bail!("Betfair single-order status reports are not supported")
    }

    async fn generate_position_status_reports(
        &self,
        _cmd: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        anyhow::bail!("Betfair position status reports are not supported")
    }

    async fn generate_order_status_reports(
        &self,
        cmd: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        self.process_pending_resync();

        let mut session_refresh = SessionRefresh::default();
        let stream_session = StreamSession {
            client: self.stream_client.as_ref(),
            app_key: self.credential.app_key(),
        };
        let result = fetch_order_status_reports_http(
            &self.http_client,
            self.core.account_id,
            self.clock.get_time_ns(),
            self.reconcile_market_ids(),
            Some(cmd),
            &self.ocm_state,
            Some(&self.emitter),
            stream_session,
            &mut session_refresh,
        )
        .await;

        apply_stream_session_refresh(
            self.http_client.as_ref(),
            self.stream_client.as_ref(),
            self.credential.app_key(),
            session_refresh,
        )
        .await;
        let reports = result?;

        log::debug!("Generated {} order status reports", reports.len());
        Ok(reports)
    }

    async fn generate_fill_reports(
        &self,
        cmd: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        self.process_pending_resync();

        let date_range = fill_report_date_range(&cmd);

        let mut session_refresh = SessionRefresh::default();
        let stream_session = StreamSession {
            client: self.stream_client.as_ref(),
            app_key: self.credential.app_key(),
        };
        let result = fetch_fill_reports_http(
            &self.http_client,
            self.core.account_id,
            self.currency,
            self.clock.get_time_ns(),
            self.reconcile_market_ids(),
            date_range,
            Some(&cmd),
            &self.ocm_state,
            stream_session,
            &mut session_refresh,
        )
        .await;

        apply_stream_session_refresh(
            self.http_client.as_ref(),
            self.stream_client.as_ref(),
            self.credential.app_key(),
            session_refresh,
        )
        .await;
        let reports = result?;

        log::debug!("Generated {} fill reports", reports.len());
        Ok(reports)
    }

    fn submit_order(&self, cmd: SubmitOrder) -> anyhow::Result<()> {
        self.process_pending_resync();

        let order = self.core.get_order(&cmd.client_order_id)?;
        if let Err(reason) = validate_order(&order) {
            self.emitter
                .emit_order_denied(&order, &reason.to_string(), Some(cmd.command_id));
            return Ok(());
        }

        if self.submissions_halted() {
            log::warn!(
                "Halting submit for {} while the execution stream is unavailable or reconciling",
                order.client_order_id(),
            );
            self.emitter.emit_order_denied(
                &order,
                &OrderDeniedReason::StreamReconciling.to_string(),
                Some(cmd.command_id),
            );
            return Ok(());
        }

        if order.is_closed() {
            log::warn!("Cannot submit closed order {}", order.client_order_id());
            return Ok(());
        }

        let instrument_id = order.instrument_id();
        let market_id = extract_market_id(&instrument_id)?;
        let (selection_id, handicap) = extract_selection_id(&instrument_id)?;

        let instruction = create_place_instruction(&order, selection_id, handicap)?;
        let collision = self
            .ocm_state
            .lock()
            .register_submission(order.client_order_id(), order.strategy_id())
            .err();

        if let Some(customer_order_ref) = collision {
            let reason = customer_order_ref_collision_reason(&customer_order_ref);
            log::warn!("Denying submit for {}: {reason}", order.client_order_id(),);
            self.emitter
                .emit_order_denied(&order, &reason, Some(cmd.command_id));
            return Ok(());
        }

        let market_version = self.get_market_version(&instrument_id);

        let params = PlaceOrdersParams {
            market_id,
            instructions: vec![instruction],
            customer_ref: Some(order_customer_ref()),
            market_version,
            customer_strategy_ref: None,
        };

        let client_order_id = order.client_order_id();
        let strategy_id = order.strategy_id();
        let command_id = cmd.command_id;

        log::debug!("OrderSubmitted client_order_id={client_order_id}");
        self.emitter.emit_order_submitted(&order, Some(command_id));

        let http_client = Arc::clone(&self.http_client);
        let emitter = self.emitter.clone();
        let clock = self.clock;
        let ocm_state = Arc::clone(&self.ocm_state);

        self.spawn_task("submit-order", async move {
            let report: PlaceExecutionReport = match http_client
                .send_betting_order(METHOD_PLACE_ORDERS, &params)
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    match classify_http_error(&e) {
                        CommandFailure::Ambiguous(_) => log::warn!(
                            "Ambiguous submit response for {client_order_id}: {e}. \
                             Order may be live, awaiting OCM reconciliation",
                        ),
                        CommandFailure::NotSent(_) | CommandFailure::VenueRejected(_) => {
                            let reason = format!("submit-order error: {e}");
                            emit_http_reject_if_unreported(
                                &ocm_state,
                                &client_order_id,
                                &reason,
                                || {
                                    let ts_event = clock.get_time_ns();
                                    emitter.emit_order_rejected_event(
                                        strategy_id,
                                        instrument_id,
                                        client_order_id,
                                        &reason,
                                        ts_event,
                                        false,
                                        Some(command_id),
                                    );
                                },
                            );
                        }
                    }
                    return Ok(());
                }
            };

            let instruction_report =
                single_instruction_report(report.instruction_reports.as_deref());
            let instruction_result = instruction_report.map(|ir| {
                classify_instruction_report(ir.status, ir.error_code, false, || {
                    format_place_instruction_reason(ir, &report)
                })
            });
            let result = classify_execution_report(
                report.status,
                report.error_code,
                instruction_result,
                || format_betfair_reason(report.error_code, None, "unknown error"),
            );

            match result {
                Err(CommandFailure::Ambiguous(_)) => {
                    log::warn!(
                        "Ambiguous submit report for {client_order_id}. \
                     Order may be live, awaiting OCM reconciliation",
                    );
                }
                Err(CommandFailure::NotSent(reason) | CommandFailure::VenueRejected(reason)) => {
                    emit_http_reject_if_unreported(&ocm_state, &client_order_id, &reason, || {
                        let ts_event = clock.get_time_ns();
                        emitter.emit_order_rejected_event(
                            strategy_id,
                            instrument_id,
                            client_order_id,
                            &reason,
                            ts_event,
                            false,
                            Some(command_id),
                        );
                    });
                }
                Ok(()) => {
                    if let Some(bet_id) = instruction_report.and_then(|ir| ir.bet_id.as_ref()) {
                        let venue_order_id = VenueOrderId::from(bet_id.as_str());
                        let ts_event = clock.get_time_ns();

                        emit_http_accept_if_claimed(
                            &ocm_state,
                            &client_order_id,
                            venue_order_id,
                            || {
                                emitter.emit_order_accepted(
                                    &order,
                                    venue_order_id,
                                    ts_event,
                                    Some(command_id),
                                );
                            },
                        );
                    } else {
                        log::warn!(
                            "Submit succeeded without a bet ID for {client_order_id}; \
                             awaiting OCM reconciliation",
                        );
                    }
                }
            }

            Ok(())
        });

        Ok(())
    }

    fn cancel_order(&self, cmd: CancelOrder) -> anyhow::Result<()> {
        self.process_pending_resync();

        let instrument_id = cmd.instrument_id;
        let venue_order_id = match cmd.venue_order_id {
            Some(venue_order_id) => venue_order_id,
            None => {
                log::warn!(
                    "Cannot cancel order {}: no venue_order_id",
                    cmd.client_order_id
                );
                return Ok(());
            }
        };
        let market_id = match extract_market_id(&instrument_id) {
            Ok(market_id) => market_id,
            Err(e) => {
                log::warn!("Cannot cancel order {}: {e}", cmd.client_order_id);
                return Ok(());
            }
        };
        let bet_id: BetId = venue_order_id.to_string();

        let params = CancelOrdersParams {
            market_id: Some(market_id),
            instructions: Some(vec![CancelInstruction {
                bet_id,
                size_reduction: None,
            }]),
            customer_ref: Some(order_customer_ref()),
        };

        let client_order_id = cmd.client_order_id;
        let strategy_id = cmd.strategy_id;
        let http_client = Arc::clone(&self.http_client);
        let emitter = self.emitter.clone();
        let ocm_state = Arc::clone(&self.ocm_state);
        let clock = self.clock;
        let sp_bet = self
            .core
            .cache()
            .order(&client_order_id)
            .is_some_and(|order| is_sp_order(&order));

        self.spawn_task("cancel-order", async move {
            let result: Result<CancelExecutionReport, _> = http_client
                .send_betting_order(METHOD_CANCEL_ORDERS, &params)
                .await;

            let report = match result {
                Ok(r) => r,
                Err(e) => {
                    match classify_http_error(&e) {
                        CommandFailure::Ambiguous(_) => log::warn!(
                            "Ambiguous cancel response for {client_order_id}, awaiting OCM reconciliation: {e}",
                        ),
                        CommandFailure::NotSent(_) => {
                            let reason = format!("cancel-order error: {e}");
                            let ts_event = clock.get_time_ns();
                            emitter.emit_order_cancel_denied_event(
                                strategy_id,
                                instrument_id,
                                client_order_id,
                                Some(venue_order_id),
                                &reason,
                                ts_event,
                                Some(cmd.command_id),
                            );
                        }
                        CommandFailure::VenueRejected(_) => {
                            let reason = format!("cancel-order error: {e}");
                            let ts_event = clock.get_time_ns();
                            emitter.emit_order_cancel_rejected_event(
                                strategy_id,
                                instrument_id,
                                client_order_id,
                                Some(venue_order_id),
                                &reason,
                                ts_event,
                                Some(cmd.command_id),
                            );
                        }
                    }
                    return Ok(());
                }
            };

            let instruction_report =
                single_instruction_report(report.instruction_reports.as_deref());
            let instruction_result = instruction_report.map(|ir| {
                classify_instruction_report(ir.status, ir.error_code, !sp_bet, || {
                    format_cancel_instruction_reason(ir.error_code, report.error_code)
                })
            });
            let result = classify_execution_report(
                report.status,
                report.error_code,
                instruction_result,
                || {
                    format_betfair_reason(report.error_code, None, "unknown error")
                },
            );

            match result {
                Ok(()) => {
                    let bet_taken_or_lapsed = instruction_report.is_some_and(|ir| {
                        ir.error_code == Some(InstructionReportErrorCode::BetTakenOrLapsed)
                    });

                    if bet_taken_or_lapsed {
                        log::debug!(
                            "Cancel {client_order_id}: BetTakenOrLapsed, treating as success",
                        );
                    }

                    let old_terminal = {
                        let mut state = ocm_state.lock();
                        let old_terminal = state
                            .terminal_orders
                            .contains(venue_order_id.as_str());
                        let pending =
                            state.take_pending_replace(client_order_id, venue_order_id.as_str());
                        if pending.is_some() && old_terminal {
                            state.retain_terminal_order(
                                client_order_id,
                                venue_order_id.as_str(),
                            );
                        }
                        pending.is_some_and(|_| old_terminal)
                    };

                    if old_terminal {
                        let ts_event = clock.get_time_ns();
                        let canceled = OrderCanceled::new(
                            emitter.trader_id(),
                            strategy_id,
                            instrument_id,
                            client_order_id,
                            UUID4::new(),
                            ts_event,
                            ts_event,
                            false,
                            Some(venue_order_id),
                            Some(emitter.account_id()),
                            None,
                            Some(cmd.command_id),
                        );
                        emitter.send_order_event(OrderEventAny::Canceled(canceled));
                    }
                }
                Err(CommandFailure::Ambiguous(_)) => log::warn!(
                    "Ambiguous cancel report for {client_order_id}, awaiting OCM reconciliation",
                ),
                Err(CommandFailure::NotSent(reason)) => {
                    let ts_event = clock.get_time_ns();
                    emitter.emit_order_cancel_denied_event(
                        strategy_id,
                        instrument_id,
                        client_order_id,
                        Some(venue_order_id),
                        &reason,
                        ts_event,
                        Some(cmd.command_id),
                    );
                }
                Err(CommandFailure::VenueRejected(reason)) => {
                    let ts_event = clock.get_time_ns();
                    emitter.emit_order_cancel_rejected_event(
                        strategy_id,
                        instrument_id,
                        client_order_id,
                        Some(venue_order_id),
                        &reason,
                        ts_event,
                        Some(cmd.command_id),
                    );
                }
            }

            Ok(())
        });

        Ok(())
    }

    fn modify_order(&self, cmd: ModifyOrder) -> anyhow::Result<()> {
        self.process_pending_resync();

        let instrument_id = cmd.instrument_id;
        let market_id = extract_market_id(&instrument_id)?;

        let venue_order_id = cmd
            .venue_order_id
            .ok_or_else(|| anyhow::anyhow!("Cannot modify order without venue_order_id"))?;
        let bet_id: BetId = venue_order_id.to_string();

        // Compare against existing order to determine actual changes
        let existing_order = self.core.get_order(&cmd.client_order_id);
        let has_price_change = match (&cmd.price, &existing_order) {
            (Some(new_price), Ok(order)) => order.price() != Some(*new_price),
            (Some(_), Err(_)) => true,
            (None, _) => false,
        };
        let has_quantity_change = match (&cmd.quantity, &existing_order) {
            (Some(new_qty), Ok(order)) => order.quantity() != *new_qty,
            (Some(_), Err(_)) => true,
            (None, _) => false,
        };

        // Betfair does not support atomic price+quantity modification
        if has_price_change && has_quantity_change {
            let ts_event = self.clock.get_time_ns();
            self.emitter.emit_order_modify_denied_event(
                cmd.strategy_id,
                instrument_id,
                cmd.client_order_id,
                Some(venue_order_id),
                "cannot modify price and quantity simultaneously on Betfair",
                ts_event,
                Some(cmd.command_id),
            );
            return Ok(());
        }

        let client_order_id = cmd.client_order_id;
        let strategy_id = cmd.strategy_id;
        let http_client = Arc::clone(&self.http_client);
        let emitter = self.emitter.clone();
        let clock = self.clock;

        if has_price_change {
            let new_price = cmd.price.unwrap().as_decimal();
            let old_bet_id = bet_id.clone();
            let update_price = cmd.price;
            let update_qty = existing_order.as_ref().ok().map(|order| order.quantity());

            // Track pending replace so the OCM handler suppresses the
            // cancel event for the old bet that Betfair emits as part
            // of the replace operation.
            self.ocm_state.lock().register_pending_replace(
                client_order_id,
                old_bet_id.clone(),
                update_qty,
            );

            let market_version = self.get_market_version(&instrument_id);

            let params = ReplaceOrdersParams {
                market_id,
                instructions: vec![ReplaceInstruction { bet_id, new_price }],
                customer_ref: Some(order_customer_ref()),
                market_version,
            };

            let ocm_state = Arc::clone(&self.ocm_state);

            self.spawn_task("modify-order-price", async move {
                let result: Result<ReplaceExecutionReport, _> = http_client
                    .send_betting_order(METHOD_REPLACE_ORDERS, &params)
                    .await;

                match result {
                    Ok(report) => {
                        let instruction_report =
                            single_instruction_report(report.instruction_reports.as_deref());
                        let instruction_result = instruction_report.map(|ir| {
                            classify_replace_instruction(
                                ir,
                                format_replace_instruction_reason(ir, &report),
                            )
                        });
                        let result = classify_execution_report(
                            report.status,
                            report.error_code,
                            instruction_result,
                            || {
                                format_betfair_reason(report.error_code, None, "unknown error")
                            },
                        );

                        match result {
                            Ok(()) => {
                                let new_bet_id = instruction_report
                                    .and_then(|ir| ir.place_instruction_report.as_ref())
                                    .and_then(|ir| ir.bet_id.as_ref());
                                let Some(new_bet_id) = new_bet_id else {
                                    ocm_state.lock().mark_pending_replace_ambiguous(
                                        client_order_id,
                                        &old_bet_id,
                                    );
                                    log::warn!(
                                        "Replace succeeded without a new bet ID for {client_order_id}; \
                                         awaiting reconciliation",
                                    );
                                    return Ok(());
                                };

                                let new_venue_order_id = VenueOrderId::from(new_bet_id.as_str());
                                let replace_was_pending = ocm_state
                                    .lock()
                                    .complete_pending_replace(
                                        client_order_id,
                                        &old_bet_id,
                                        new_venue_order_id,
                                    )
                                    .is_some();

                                if replace_was_pending
                                    && let Some(quantity) = update_qty
                                {
                                    let ts_event = clock.get_time_ns();
                                    let updated = OrderUpdated::new(
                                        emitter.trader_id(),
                                        strategy_id,
                                        instrument_id,
                                        client_order_id,
                                        quantity,
                                        UUID4::new(),
                                        ts_event,
                                        ts_event,
                                        false,
                                        Some(new_venue_order_id),
                                        Some(emitter.account_id()),
                                        update_price,
                                        None,
                                        None,
                                        false,
                                        Some(cmd.command_id),
                                    );
                                    emitter.send_order_event(OrderEventAny::Updated(updated));
                                }
                            }
                            Err(CommandFailure::Ambiguous(_)) => {
                                ocm_state.lock().mark_pending_replace_ambiguous(
                                    client_order_id,
                                    &old_bet_id,
                                );
                                log::warn!(
                                    "Ambiguous replace report for {client_order_id}, awaiting reconciliation",
                                );
                            }
                            Err(CommandFailure::VenueRejected(reason))
                                if replace_cancelled_without_replacement(instruction_report) =>
                            {
                                let replace_was_pending = {
                                    let mut state = ocm_state.lock();
                                    let replace_was_pending = state
                                        .take_pending_replace(client_order_id, &old_bet_id)
                                        .is_some();

                                    if replace_was_pending {
                                        state.mark_canceled_replace(
                                            client_order_id,
                                            &old_bet_id,
                                        );
                                    }
                                    replace_was_pending
                                };

                                if !replace_was_pending {
                                    return Ok(());
                                }
                                log::warn!(
                                    "Replace canceled {client_order_id} without placing its replacement: {reason}",
                                );
                                let ts_event = clock.get_time_ns();
                                let canceled = OrderCanceled::new(
                                    emitter.trader_id(),
                                    strategy_id,
                                    instrument_id,
                                    client_order_id,
                                    UUID4::new(),
                                    ts_event,
                                    ts_event,
                                    false,
                                    Some(venue_order_id),
                                    Some(emitter.account_id()),
                                    None,
                                    Some(cmd.command_id),
                                );
                                emitter.send_order_event(OrderEventAny::Canceled(canceled));
                            }
                            Err(
                                ref failure @ (CommandFailure::NotSent(ref reason)
                                | CommandFailure::VenueRejected(ref reason)),
                            ) => {
                                emit_replace_failure(
                                    &ocm_state,
                                    &emitter,
                                    clock,
                                    strategy_id,
                                    instrument_id,
                                    client_order_id,
                                    venue_order_id,
                                    &old_bet_id,
                                    reason,
                                    failure,
                                    cmd.command_id,
                                );
                            }
                        }
                    }
                    Err(e) => {
                        match classify_http_error(&e) {
                            CommandFailure::Ambiguous(_) => {
                                ocm_state.lock().mark_pending_replace_ambiguous(
                                    client_order_id,
                                    &old_bet_id,
                                );
                                log::warn!(
                                    "Ambiguous replace response for {client_order_id}, awaiting reconciliation: {e}",
                                );
                            }
                            failure @ (CommandFailure::NotSent(_)
                            | CommandFailure::VenueRejected(_)) => {
                                emit_replace_failure(
                                    &ocm_state,
                                    &emitter,
                                    clock,
                                    strategy_id,
                                    instrument_id,
                                    client_order_id,
                                    venue_order_id,
                                    &old_bet_id,
                                    &format!("modify-order error: {e}"),
                                    &failure,
                                    cmd.command_id,
                                );
                            }
                        }
                    }
                }

                Ok(())
            });
        } else if has_quantity_change {
            // Quantity reduction via partial cancel
            let order = self.core.get_order(&client_order_id)?;
            let original_quantity = order.quantity();
            let requested_quantity = cmd.quantity.unwrap();
            let existing_qty = original_quantity.as_decimal();
            let new_qty = requested_quantity.as_decimal();

            if new_qty >= existing_qty {
                let ts_event = self.clock.get_time_ns();
                self.emitter.emit_order_modify_denied_event(
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    Some(venue_order_id),
                    "can only reduce quantity on Betfair",
                    ts_event,
                    Some(cmd.command_id),
                );
                return Ok(());
            }

            let size_reduction = existing_qty - new_qty;
            let reduction_bet_id = bet_id.clone();
            let params = CancelOrdersParams {
                market_id: Some(market_id),
                instructions: Some(vec![CancelInstruction {
                    bet_id,
                    size_reduction: Some(size_reduction),
                }]),
                customer_ref: Some(order_customer_ref()),
            };

            // Register before sending so OCM can resolve before REST
            self.ocm_state.lock().register_pending_reduction(
                client_order_id,
                reduction_bet_id.clone(),
                original_quantity,
                requested_quantity,
            );

            let ocm_state = Arc::clone(&self.ocm_state);

            self.spawn_task("modify-order-quantity", async move {
                let result: Result<CancelExecutionReport, _> = http_client
                    .send_betting_order(METHOD_CANCEL_ORDERS, &params)
                    .await;

                match result {
                    Err(e) => {
                        match classify_http_error(&e) {
                            CommandFailure::Ambiguous(_) => log::warn!(
                                "Ambiguous quantity reduction for {client_order_id}, awaiting reconciliation: {e}",
                            ),
                            CommandFailure::NotSent(_) => {
                                ocm_state
                                    .lock()
                                    .clear_pending_reduction(&client_order_id, &reduction_bet_id);

                                let ts_event = clock.get_time_ns();
                                emitter.emit_order_modify_denied_event(
                                    strategy_id,
                                    instrument_id,
                                    client_order_id,
                                    Some(venue_order_id),
                                    &format!("modify-order error: {e}"),
                                    ts_event,
                                    Some(cmd.command_id),
                                );
                            }
                            CommandFailure::VenueRejected(_) => {
                                ocm_state
                                    .lock()
                                    .clear_pending_reduction(&client_order_id, &reduction_bet_id);

                                let ts_event = clock.get_time_ns();
                                emitter.emit_order_modify_rejected_event(
                                    strategy_id,
                                    instrument_id,
                                    client_order_id,
                                    Some(venue_order_id),
                                    &format!("modify-order error: {e}"),
                                    ts_event,
                                    Some(cmd.command_id),
                                );
                            }
                        }
                    }
                    Ok(report) => {
                        let instruction_report =
                            single_instruction_report(report.instruction_reports.as_deref());
                        let instruction_result = instruction_report.map(|ir| {
                            classify_instruction_report(ir.status, ir.error_code, false, || {
                                format_cancel_instruction_reason(ir.error_code, report.error_code)
                            })
                        });
                        let result = classify_execution_report(
                            report.status,
                            report.error_code,
                            instruction_result,
                            || {
                                format_betfair_reason(report.error_code, None, "unknown error")
                            },
                        );

                        match result {
                            Err(CommandFailure::Ambiguous(_)) => log::warn!(
                                "Ambiguous quantity reduction report for {client_order_id}, awaiting reconciliation",
                            ),
                            Err(CommandFailure::NotSent(reason)) => {
                                ocm_state
                                    .lock()
                                    .clear_pending_reduction(&client_order_id, &reduction_bet_id);

                                let ts_event = clock.get_time_ns();
                                emitter.emit_order_modify_denied_event(
                                    strategy_id,
                                    instrument_id,
                                    client_order_id,
                                    Some(venue_order_id),
                                    &reason,
                                    ts_event,
                                    Some(cmd.command_id),
                                );
                            }
                            Err(CommandFailure::VenueRejected(reason)) => {
                                ocm_state
                                    .lock()
                                    .clear_pending_reduction(&client_order_id, &reduction_bet_id);

                                let ts_event = clock.get_time_ns();
                                emitter.emit_order_modify_rejected_event(
                                    strategy_id,
                                    instrument_id,
                                    client_order_id,
                                    Some(venue_order_id),
                                    &reason,
                                    ts_event,
                                    Some(cmd.command_id),
                                );
                            }
                            Ok(()) => {
                                let Some(updated_quantity) = instruction_report
                                    .and_then(|ir| ir.size_cancelled)
                                    .and_then(|cancelled| {
                                        parse_betfair_quantity(existing_qty - cancelled).ok()
                                    })
                                else {
                                    log::warn!(
                                        "Quantity reduction succeeded without a valid cancelled size for {client_order_id}; \
                                         awaiting reconciliation",
                                    );
                                    return Ok(());
                                };

                                let newly_resolved = ocm_state
                                    .lock()
                                    .complete_pending_reduction(
                                        &client_order_id,
                                        &reduction_bet_id,
                                        updated_quantity,
                                    );

                                if !newly_resolved {
                                    log::debug!(
                                        "Suppressing late reduction update for {client_order_id}: \
                                         already resolved from another channel",
                                    );
                                    return Ok(());
                                }

                                let ts_event = clock.get_time_ns();
                                let updated = OrderUpdated::new(
                                    emitter.trader_id(),
                                    strategy_id,
                                    instrument_id,
                                    client_order_id,
                                    updated_quantity,
                                    UUID4::new(),
                                    ts_event,
                                    ts_event,
                                    false,
                                    Some(venue_order_id),
                                    Some(emitter.account_id()),
                                    None,
                                    None,
                                    None,
                                    false,
                                    Some(cmd.command_id),
                                );
                                emitter.send_order_event(OrderEventAny::Updated(updated));
                            }
                        }
                    }
                }

                Ok(())
            });
        } else {
            let ts_event = self.clock.get_time_ns();
            self.emitter.emit_order_modify_denied_event(
                strategy_id,
                instrument_id,
                client_order_id,
                Some(venue_order_id),
                "no effective change in price or quantity",
                ts_event,
                Some(cmd.command_id),
            );
        }

        Ok(())
    }

    fn cancel_all_orders(&self, cmd: CancelAllOrders) -> anyhow::Result<()> {
        self.process_pending_resync();

        let instrument_id = cmd.instrument_id;
        let market_id = match extract_market_id(&instrument_id) {
            Ok(market_id) => market_id,
            Err(e) => {
                log::warn!("Cannot cancel all orders for {instrument_id}: {e}");
                return Ok(());
            }
        };

        let Some(order_side) = cmd.order_side else {
            let params = CancelOrdersParams {
                market_id: Some(market_id),
                instructions: None,
                customer_ref: Some(order_customer_ref()),
            };

            let http_client = Arc::clone(&self.http_client);

            self.spawn_task("cancel-all-orders", async move {
                let result = http_client
                    .send_betting_order::<serde_json::Value, _>(METHOD_CANCEL_ORDERS, &params)
                    .await;

                if let Err(e) = result {
                    log::warn!("Failed to cancel all orders: {e}");
                }

                Ok(())
            });

            return Ok(());
        };

        let cache = self.core.cache();
        let orders = cache.orders_open_refs(
            Some(&self.core.venue),
            Some(&instrument_id),
            None,
            Some(&self.core.account_id),
            Some(order_side),
        );
        let mut cancels = Vec::with_capacity(orders.len());

        for order in orders {
            let client_order_id = order.client_order_id();
            if cache.client_id(&client_order_id) != Some(&self.core.client_id) {
                continue;
            }

            let Some(venue_order_id) = order.venue_order_id() else {
                log::warn!(
                    "Cannot cancel all {order_side} orders for {instrument_id}: \
                     order {client_order_id} has no venue_order_id",
                );
                return Ok(());
            };

            cancels.push(CancelOrderData {
                command_id: cmd.causation_id.unwrap_or(cmd.command_id),
                strategy_id: order.strategy_id(),
                instrument_id: order.instrument_id(),
                client_order_id,
                venue_order_id,
                sp_bet: is_sp_order(&order),
            });
        }
        drop(cache);

        if cancels.is_empty() {
            return Ok(());
        }

        self.spawn_cancel_orders("cancel-all-orders-by-side", market_id, cancels, false);

        Ok(())
    }

    fn batch_cancel_orders(&self, cmd: BatchCancelOrders) -> anyhow::Result<()> {
        self.process_pending_resync();

        let instrument_id = cmd.instrument_id;
        let market_id = match extract_market_id(&instrument_id) {
            Ok(market_id) => market_id,
            Err(e) => {
                log::warn!("Cannot batch cancel orders for {instrument_id}: {e}");
                return Ok(());
            }
        };

        let mut cancels = Vec::new();

        let cache = self.core.cache();

        for cancel in &cmd.cancels {
            match cancel.venue_order_id {
                Some(venue_order_id) => {
                    let sp_bet = cache
                        .order(&cancel.client_order_id)
                        .is_some_and(|order| is_sp_order(&order));
                    cancels.push(CancelOrderData {
                        command_id: cancel.command_id,
                        strategy_id: cancel.strategy_id,
                        instrument_id: cancel.instrument_id,
                        client_order_id: cancel.client_order_id,
                        venue_order_id,
                        sp_bet,
                    });
                }
                None => {
                    log::warn!(
                        "Cannot batch cancel order {}: no venue_order_id",
                        cancel.client_order_id,
                    );
                }
            }
        }

        if cancels.is_empty() {
            return Ok(());
        }

        self.spawn_cancel_orders("batch-cancel-orders", market_id, cancels, true);

        Ok(())
    }

    fn submit_order_list(&self, cmd: SubmitOrderList) -> anyhow::Result<()> {
        self.process_pending_resync();

        let orders = self.core.get_orders_for_list(&cmd.order_list)?;
        let command_id = cmd.command_id;

        if let Some(reason) = orders.iter().find_map(|order| validate_order(order).err()) {
            let reason = reason.to_string();

            for order in &orders {
                self.emitter
                    .emit_order_denied(order, &reason, Some(command_id));
            }

            return Ok(());
        }

        if self.submissions_halted() {
            log::warn!(
                "Halting submit_order_list ({} orders) while the execution stream is \
                 unavailable or reconciling",
                cmd.order_list.client_order_ids.len(),
            );

            let denied = OrderDeniedReason::StreamReconciling.to_string();

            for client_order_id in &cmd.order_list.client_order_ids {
                if let Ok(order) = self.core.get_order(client_order_id) {
                    self.emitter
                        .emit_order_denied(&order, &denied, Some(command_id));
                }
            }
            return Ok(());
        }

        let instrument_id = cmd.instrument_id;
        let market_id = extract_market_id(&instrument_id)?;
        let (selection_id, handicap) = extract_selection_id(&instrument_id)?;

        let mut candidates = Vec::new();

        for order in orders {
            if order.is_closed() {
                log::warn!("Skipping closed order {}", order.client_order_id());
                continue;
            }

            let instruction = create_place_instruction(&order, selection_id, handicap)?;
            candidates.push((instruction, order));
        }

        let mut instructions = Vec::new();
        let mut order_snapshots = Vec::new();
        let mut collisions = Vec::new();
        {
            let mut state = self.ocm_state.lock();

            for (instruction, order) in candidates {
                match state.register_submission(order.client_order_id(), order.strategy_id()) {
                    Ok(()) => {
                        instructions.push(instruction);
                        order_snapshots.push((order.client_order_id(), order.strategy_id(), order));
                    }
                    Err(customer_order_ref) => {
                        collisions.push((order, customer_order_ref));
                    }
                }
            }
        }

        for (order, customer_order_ref) in collisions {
            let reason = customer_order_ref_collision_reason(&customer_order_ref);
            log::warn!(
                "Denying order list leg {}: {reason}",
                order.client_order_id(),
            );
            self.emitter
                .emit_order_denied(&order, &reason, Some(command_id));
        }

        if instructions.is_empty() {
            return Ok(());
        }

        let market_version = self.get_market_version(&instrument_id);

        let params = PlaceOrdersParams {
            market_id,
            instructions,
            customer_ref: Some(order_customer_ref()),
            market_version,
            customer_strategy_ref: None,
        };

        for (_, _, order) in &order_snapshots {
            log::debug!("OrderSubmitted client_order_id={}", order.client_order_id());
            self.emitter.emit_order_submitted(order, Some(command_id));
        }

        let http_client = Arc::clone(&self.http_client);
        let emitter = self.emitter.clone();
        let clock = self.clock;
        let ocm_state = Arc::clone(&self.ocm_state);

        self.spawn_task("submit-order-list", async move {
            let report: PlaceExecutionReport = match http_client
                .send_betting_order(METHOD_PLACE_ORDERS, &params)
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    match classify_http_error(&e) {
                        CommandFailure::Ambiguous(_) => log::warn!(
                            "Ambiguous submit response for order list: {e}. \
                             Orders may be live, awaiting OCM reconciliation",
                        ),
                        CommandFailure::NotSent(_) | CommandFailure::VenueRejected(_) => {
                            let ts_event = clock.get_time_ns();
                            let reason = format!("submit-order-list error: {e}");

                            for (client_oid, strategy_id, _) in &order_snapshots {
                                emit_http_reject_if_unreported(
                                    &ocm_state,
                                    client_oid,
                                    &reason,
                                    || {
                                        emitter.emit_order_rejected_event(
                                            *strategy_id,
                                            instrument_id,
                                            *client_oid,
                                            &reason,
                                            ts_event,
                                            false,
                                            Some(command_id),
                                        );
                                    },
                                );
                            }
                        }
                    }
                    return Ok(());
                }
            };

            let instruction_reports = report.instruction_reports.as_deref().unwrap_or_default();
            if instruction_reports.len() > order_snapshots.len() {
                log::warn!(
                    "Order list returned {} reports for {} instructions; ignoring unmatched reports",
                    instruction_reports.len(),
                    order_snapshots.len(),
                );
            }

            for (index, (client_oid, strategy_id, order)) in
                order_snapshots.iter().enumerate()
            {
                let instruction_report = instruction_reports.get(index);
                let instruction_result = instruction_report.map(|ir| {
                    classify_instruction_report(ir.status, ir.error_code, false, || {
                        format_place_instruction_reason(ir, &report)
                    })
                });
                let result = classify_execution_report(
                    report.status,
                    report.error_code,
                    instruction_result,
                    || {
                        format_betfair_reason(report.error_code, None, "unknown error")
                    },
                );

                match result {
                    Ok(()) => {
                        if let Some(bet_id) = instruction_report.and_then(|ir| ir.bet_id.as_ref()) {
                            let venue_order_id = VenueOrderId::from(bet_id.as_str());
                            let ts_event = clock.get_time_ns();
                            emit_http_accept_if_claimed(
                                &ocm_state,
                                client_oid,
                                venue_order_id,
                                || {
                                    emitter.emit_order_accepted(
                                        order,
                                        venue_order_id,
                                        ts_event,
                                        Some(command_id),
                                    );
                                },
                            );
                        } else {
                            log::warn!(
                                "Submit succeeded without a bet ID for {client_oid}; \
                                 awaiting OCM reconciliation",
                            );
                        }
                    }
                    Err(CommandFailure::Ambiguous(_)) => log::warn!(
                        "Ambiguous submit result for {client_oid}, awaiting OCM reconciliation",
                    ),
                    Err(
                        CommandFailure::NotSent(reason)
                        | CommandFailure::VenueRejected(reason),
                    ) => {
                        emit_http_reject_if_unreported(
                            &ocm_state,
                            client_oid,
                            &reason,
                            || {
                                let ts_event = clock.get_time_ns();
                                emitter.emit_order_rejected_event(
                                    *strategy_id,
                                    instrument_id,
                                    *client_oid,
                                    &reason,
                                    ts_event,
                                    false,
                                    Some(command_id),
                                );
                            },
                        );
                    }
                }
            }

            Ok(())
        });

        Ok(())
    }
}

const MAX_CANCEL_ORDERS_INSTRUCTIONS: usize = 60;

#[derive(Clone, Copy, Debug)]
struct CancelOrderData {
    command_id: UUID4,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    sp_bet: bool,
}

impl BetfairExecutionClient {
    fn spawn_cancel_orders(
        &self,
        task_name: &'static str,
        market_id: String,
        cancels: Vec<CancelOrderData>,
        emit_rejections: bool,
    ) {
        let http_client = Arc::clone(&self.http_client);
        let emitter = self.emitter.clone();
        let clock = self.clock;

        self.spawn_task(task_name, async move {
            for cancels in cancels.chunks(MAX_CANCEL_ORDERS_INSTRUCTIONS) {
                let params = CancelOrdersParams {
                    market_id: Some(market_id.clone()),
                    instructions: Some(
                        cancels
                            .iter()
                            .map(|cancel| CancelInstruction {
                                bet_id: cancel.venue_order_id.to_string(),
                                size_reduction: None,
                            })
                            .collect(),
                    ),
                    customer_ref: Some(order_customer_ref()),
                };
                let report: CancelExecutionReport = match http_client
                    .send_betting_order(METHOD_CANCEL_ORDERS, &params)
                    .await
                {
                    Ok(report) => report,
                    Err(e) => {
                        match classify_http_error(&e) {
                            CommandFailure::Ambiguous(_) => log::warn!(
                                "Ambiguous {task_name} response for {} orders, awaiting OCM reconciliation: {e}",
                                cancels.len(),
                            ),
                            CommandFailure::NotSent(_) => {
                                let reason = format!("{task_name} error: {e}");
                                emit_cancel_denials(&emitter, clock, cancels, &reason);
                            }
                            CommandFailure::VenueRejected(_) => {
                                let reason = format!("{task_name} error: {e}");

                                if emit_rejections {
                                    let ts_event = clock.get_time_ns();

                                    for cancel in cancels {
                                        emitter.emit_order_cancel_rejected_event(
                                            cancel.strategy_id,
                                            cancel.instrument_id,
                                            cancel.client_order_id,
                                            Some(cancel.venue_order_id),
                                            &reason,
                                            ts_event,
                                            Some(cancel.command_id),
                                        );
                                    }
                                } else {
                                    for cancel in cancels {
                                        log::warn!(
                                            "Cancel {} was rejected: {reason}",
                                            cancel.client_order_id,
                                        );
                                    }
                                }
                            }
                        }
                        continue;
                    }
                };

                let instruction_reports = report.instruction_reports.as_deref().unwrap_or_default();
                if instruction_reports.len() > cancels.len() {
                    log::warn!(
                        "{task_name} returned {} reports for {} instructions; ignoring unmatched reports",
                        instruction_reports.len(),
                        cancels.len(),
                    );
                }

                for (index, cancel) in cancels.iter().enumerate() {
                    let instruction_report = instruction_reports.get(index);
                    let instruction_result = instruction_report.map(|ir| {
                        classify_instruction_report(ir.status, ir.error_code, !cancel.sp_bet, || {
                            format_cancel_instruction_reason(ir.error_code, report.error_code)
                        })
                    });
                    let result = classify_execution_report(
                        report.status,
                        report.error_code,
                        instruction_result,
                        || format_betfair_reason(report.error_code, None, "unknown error"),
                    );

                    match result {
                        Ok(()) => {
                            if instruction_report.is_some_and(|ir| {
                                ir.error_code == Some(InstructionReportErrorCode::BetTakenOrLapsed)
                            }) {
                                log::debug!(
                                    "Cancel {}: BetTakenOrLapsed, treating as success",
                                    cancel.client_order_id,
                                );
                            }
                        }
                        Err(CommandFailure::Ambiguous(_)) => log::warn!(
                            "Ambiguous cancel result for {}, awaiting OCM reconciliation",
                            cancel.client_order_id,
                        ),
                        Err(CommandFailure::NotSent(reason)) => {
                            emit_cancel_denials(
                                &emitter,
                                clock,
                                std::slice::from_ref(cancel),
                                &reason,
                            );
                        }
                        Err(CommandFailure::VenueRejected(reason)) => {
                            if emit_rejections {
                                emitter.emit_order_cancel_rejected_event(
                                    cancel.strategy_id,
                                    cancel.instrument_id,
                                    cancel.client_order_id,
                                    Some(cancel.venue_order_id),
                                    &reason,
                                    clock.get_time_ns(),
                                    Some(cancel.command_id),
                                );
                            } else {
                                log::warn!(
                                    "Cancel {} was rejected: {reason}",
                                    cancel.client_order_id,
                                );
                            }
                        }
                    }
                }
            }

            Ok(())
        });
    }
}

fn emit_cancel_denials(
    emitter: &ExecutionEventEmitter,
    clock: &AtomicTime,
    cancels: &[CancelOrderData],
    reason: &str,
) {
    let ts_event = clock.get_time_ns();

    for cancel in cancels {
        emitter.emit_order_cancel_denied_event(
            cancel.strategy_id,
            cancel.instrument_id,
            cancel.client_order_id,
            Some(cancel.venue_order_id),
            reason,
            ts_event,
            Some(cancel.command_id),
        );
    }
}

const BETFAIR_SUPPORTED_ORDER_TYPES: &[OrderType] = &[OrderType::Market, OrderType::Limit];

fn validate_order(order: &impl Order) -> Result<(), OrderDeniedReason> {
    if order.is_reduce_only() {
        return Err(OrderDeniedReason::UnsupportedReduceOnly);
    }

    let order_type = order.order_type();
    if !BETFAIR_SUPPORTED_ORDER_TYPES.contains(&order_type) {
        return Err(OrderDeniedReason::UnsupportedOrderType { order_type });
    }

    if order_type == OrderType::Market && order.time_in_force() != TimeInForce::AtTheClose {
        return Err(OrderDeniedReason::UnsupportedTimeInForce(
            order.time_in_force(),
        ));
    }

    Ok(())
}

// SP bets cannot be cancelled once placed.
fn is_sp_order(order: &OrderAny) -> bool {
    matches!(
        order.time_in_force(),
        TimeInForce::AtTheClose | TimeInForce::AtTheOpen
    )
}

fn create_place_instruction(
    order: &impl Order,
    selection_id: SelectionId,
    handicap: Decimal,
) -> anyhow::Result<PlaceInstruction> {
    let side = BetfairSide::from(order.order_side());
    let size = order.quantity().as_decimal();
    let handicap = (handicap != Decimal::ZERO).then_some(handicap);
    let customer_order_ref = Some(make_customer_order_ref(order.client_order_id().as_str()));

    match order.order_type() {
        OrderType::Limit => {
            let price = order
                .price()
                .ok_or_else(|| anyhow::anyhow!("Limit order missing price"))?
                .as_decimal();

            if matches!(
                order.time_in_force(),
                TimeInForce::AtTheClose | TimeInForce::AtTheOpen
            ) {
                return Ok(PlaceInstruction {
                    order_type: BetfairOrderType::LimitOnClose,
                    selection_id,
                    handicap,
                    side,
                    limit_order: None,
                    limit_on_close_order: Some(LimitOnCloseOrder {
                        liability: size,
                        price,
                    }),
                    market_on_close_order: None,
                    customer_order_ref,
                });
            }

            let (persistence_type, time_in_force, min_fill_size) = match order.time_in_force() {
                TimeInForce::Ioc => (
                    None,
                    Some(BetfairTimeInForce::FillOrKill),
                    Some(Decimal::ZERO),
                ),
                TimeInForce::Fok => (None, Some(BetfairTimeInForce::FillOrKill), None),
                TimeInForce::Gtc => (Some(PersistenceType::Persist), None, None),
                _ => (Some(PersistenceType::Lapse), None, None),
            };

            Ok(PlaceInstruction {
                order_type: BetfairOrderType::Limit,
                selection_id,
                handicap,
                side,
                limit_order: Some(LimitOrder {
                    size,
                    price,
                    persistence_type,
                    time_in_force,
                    min_fill_size,
                    bet_target_type: None,
                    bet_target_size: None,
                }),
                limit_on_close_order: None,
                market_on_close_order: None,
                customer_order_ref,
            })
        }
        OrderType::Market => {
            if order.time_in_force() != TimeInForce::AtTheClose {
                anyhow::bail!(
                    "Market orders on Betfair are only supported with AtTheClose \
                     time in force (BSP MarketOnClose)"
                );
            }

            Ok(PlaceInstruction {
                order_type: BetfairOrderType::MarketOnClose,
                selection_id,
                handicap,
                side,
                limit_order: None,
                limit_on_close_order: None,
                market_on_close_order: Some(MarketOnCloseOrder { liability: size }),
                customer_order_ref,
            })
        }
        other => anyhow::bail!("Unsupported order type for Betfair: {other:?}"),
    }
}

fn customer_order_ref_collision_reason(customer_order_ref: &str) -> String {
    OrderDeniedReason::ValidationFailed {
        detail: format!(
            "customerOrderRef {customer_order_ref} collides with another tracked order"
        ),
    }
    .to_string()
}

// Even states admit submissions; each halt advances to a distinct odd generation.
// The commit lock makes generation validation, publication, and reopening one boundary.
#[derive(Debug)]
struct ReconciliationGate {
    state: AtomicU64,
    commit_lock: Mutex<()>,
    state_tx: tokio::sync::watch::Sender<u64>,
}

impl Default for ReconciliationGate {
    fn default() -> Self {
        let (state_tx, _) = tokio::sync::watch::channel(0);
        Self {
            state: AtomicU64::new(0),
            commit_lock: Mutex::new(()),
            state_tx,
        }
    }
}

impl ReconciliationGate {
    fn is_halted(&self) -> bool {
        self.state.load(Ordering::Acquire) & 1 == 1
    }

    fn halt(&self) -> u64 {
        let _commit = self.commit_lock.lock();
        let mut current = self.state.load(Ordering::Acquire);

        loop {
            let next = if current == u64::MAX {
                current
            } else if current & 1 == 0 {
                current + 1
            } else {
                current.saturating_add(2)
            };

            if next == current {
                return current;
            }

            match self.state.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    self.state_tx.send_replace(next);
                    return next;
                }
                Err(actual) => current = actual,
            }
        }
    }

    fn try_resume_locked(&self, generation: u64) -> bool {
        generation != u64::MAX
            && generation & 1 == 1
            && self
                .state
                .compare_exchange(
                    generation,
                    generation + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok_and(|_| {
                    self.state_tx.send_replace(generation + 1);
                    true
                })
    }

    fn is_current(&self, generation: u64) -> bool {
        self.state.load(Ordering::Acquire) == generation
    }

    fn current_generation(&self) -> u64 {
        self.state.load(Ordering::Acquire)
    }

    fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.state_tx.subscribe()
    }

    fn commit<F>(&self, generation: u64, publish: F) -> anyhow::Result<bool>
    where
        F: FnOnce() -> anyhow::Result<()>,
    {
        let _commit = self.commit_lock.lock();

        if !self.is_current(generation) {
            return Ok(false);
        }

        publish()?;
        Ok(self.try_resume_locked(generation))
    }

    fn clear(&self) {
        let _commit = self.commit_lock.lock();
        let mut current = self.state.load(Ordering::Acquire);

        while current & 1 == 1 {
            match self.state.compare_exchange_weak(
                current,
                current.wrapping_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    self.state_tx.send_replace(current.wrapping_add(1));
                    return;
                }
                Err(actual) => current = actual,
            }
        }
    }
}

fn commit_post_reconnect_mass_status(
    gate: &ReconciliationGate,
    generation: u64,
    ocm_state: &Arc<Mutex<OcmState>>,
    emitter: &ExecutionEventEmitter,
    mut recovery: MassStatusSnapshot,
) -> anyhow::Result<Option<(usize, usize, Option<AccountState>)>> {
    let account_state = recovery.account_state.take();
    let mut committed = None;
    let published = gate.commit(generation, || {
        let mut state = ocm_state.lock();
        let mut staged_state = state.clone();
        let (mass_status, updates) = recovery.build(&mut staged_state, emitter)?;
        let order_count = mass_status.order_reports().len();
        let fill_count = mass_status
            .fill_reports()
            .values()
            .map(Vec::len)
            .sum::<usize>();

        for update in updates {
            emitter.try_send_order_event(update)?;
        }
        emitter.try_send_execution_report(ExecutionReport::MassStatus(Box::new(mass_status)))?;
        *state = staged_state;
        committed = Some((order_count, fill_count, account_state));
        Ok(())
    })?;
    Ok(published.then(|| committed.expect("published recovery result must be present")))
}

#[derive(Debug)]
struct ReceivedOcm {
    message: OCM,
    ts_init: UnixNanos,
}

struct OcmProcessingContext<'a> {
    account_id: AccountId,
    currency: Currency,
    emitter: &'a ExecutionEventEmitter,
    ocm_state: &'a Arc<Mutex<OcmState>>,
    data_sender: &'a EventSender<DataEvent>,
    ignore_external_orders: bool,
    account_refresh_tx: Option<&'a tokio::sync::mpsc::UnboundedSender<()>>,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CancelAction {
    Emit,
    Suppress,
    RecloseAfterFill,
}

impl CancelAction {
    fn should_reclose_after_fill(
        self,
        order_status: OrderStatus,
        has_fill: bool,
        is_canceled_replace: bool,
    ) -> bool {
        if self != Self::RecloseAfterFill || !has_fill {
            return false;
        }

        match order_status {
            OrderStatus::Canceled => true,
            OrderStatus::PartiallyFilled => is_canceled_replace,
            _ => false,
        }
    }
}

fn resolve_cancel_action(
    state: &OcmState,
    order: &UnmatchedOrder,
    client_order_id: Option<&ClientOrderId>,
) -> CancelAction {
    let Some(client_order_id) = client_order_id else {
        return CancelAction::Emit;
    };

    if state.is_canceled_replace(&order.id) {
        return CancelAction::RecloseAfterFill;
    }

    if !is_terminal_cancel(order) {
        return CancelAction::Emit;
    }

    if state.is_retained_terminal_order(client_order_id) {
        CancelAction::RecloseAfterFill
    } else if state.should_suppress_cancel(client_order_id, &order.id) {
        CancelAction::Suppress
    } else {
        CancelAction::Emit
    }
}

fn is_terminal_cancel(order: &UnmatchedOrder) -> bool {
    order.status == StreamingOrderStatus::ExecutionComplete && has_cancel_quantity(order)
}

struct UnmatchedOrderContext<'a> {
    order: &'a UnmatchedOrder,
    instrument_id: InstrumentId,
    account_id: AccountId,
    currency: Currency,
    emitter: &'a ExecutionEventEmitter,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
}

#[derive(Default)]
struct FetchedOrderStatusReports {
    orders: Vec<CurrentOrderSummary>,
    reports: Vec<OrderStatusReport>,
    active_quantities: AHashMap<String, Quantity>,
    voided_quantities: AHashMap<String, Quantity>,
    ambiguous_replaces: AHashMap<(ClientOrderId, String), UUID4>,
}

/// Paginates `list_current_orders` into `OrderStatusReport`s without touching
/// the engine cache, so it is callable from any tokio task.
#[expect(
    clippy::too_many_arguments,
    reason = "report context and stream session state remain explicit at the HTTP boundary"
)]
async fn fetch_order_status_reports_http(
    http_client: &Arc<BetfairHttpClient>,
    account_id: AccountId,
    ts_init: UnixNanos,
    market_ids: Option<Vec<String>>,
    filter: Option<&GenerateOrderStatusReports>,
    ocm_state: &Arc<Mutex<OcmState>>,
    emitter: Option<&ExecutionEventEmitter>,
    stream_session: StreamSession<'_>,
    session_refresh: &mut SessionRefresh,
) -> anyhow::Result<Vec<OrderStatusReport>> {
    let fetched = collect_order_status_reports_http(
        http_client,
        account_id,
        ts_init,
        market_ids,
        filter,
        ocm_state,
        stream_session,
        session_refresh,
    )
    .await?;
    Ok(finish_order_status_reports(
        fetched, filter, ocm_state, emitter, false,
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "report context and stream session state remain explicit at the HTTP boundary"
)]
async fn collect_order_status_reports_http(
    http_client: &Arc<BetfairHttpClient>,
    account_id: AccountId,
    ts_init: UnixNanos,
    market_ids: Option<Vec<String>>,
    filter: Option<&GenerateOrderStatusReports>,
    ocm_state: &Arc<Mutex<OcmState>>,
    stream_session: StreamSession<'_>,
    session_refresh: &mut SessionRefresh,
) -> anyhow::Result<FetchedOrderStatusReports> {
    let market_ids = if let Some(instrument_id) = filter
        .filter(|filter| filter.open_only)
        .and_then(|filter| filter.instrument_id)
    {
        let market_id = extract_market_id(&instrument_id)?;

        if market_ids
            .as_ref()
            .is_some_and(|market_ids| !market_ids.contains(&market_id))
        {
            return Ok(FetchedOrderStatusReports::default());
        }

        Some(vec![market_id])
    } else {
        market_ids
    };

    let mut fetched = fetch_order_status_reports_snapshot_http(
        http_client,
        account_id,
        ts_init,
        market_ids,
        filter.is_some_and(|filter| filter.open_only),
        ocm_state,
        stream_session,
        session_refresh,
    )
    .await?;

    if let Some(filter) = filter {
        fetched.reports.retain(|report| {
            filter
                .instrument_id
                .is_none_or(|instrument_id| report.instrument_id == instrument_id)
        });
    }

    Ok(fetched)
}

fn finish_order_status_reports(
    mut fetched: FetchedOrderStatusReports,
    filter: Option<&GenerateOrderStatusReports>,
    ocm_state: &Arc<Mutex<OcmState>>,
    emitter: Option<&ExecutionEventEmitter>,
    guard_pending_replaces: bool,
) -> Vec<OrderStatusReport> {
    let mut state = ocm_state.lock();
    assign_report_owners(&mut fetched.reports, &state);

    if let Some(emitter) = emitter {
        let updates = resolve_pending_modifies_in_state(
            &mut fetched.reports,
            &fetched.active_quantities,
            &fetched.voided_quantities,
            &mut state,
            emitter,
            guard_pending_replaces.then_some(&fetched.ambiguous_replaces),
        );

        for update in updates {
            emitter.send_order_event(update);
        }
    }

    drop(state);

    if let Some(filter) = filter {
        retain_order_status_reports(&mut fetched.reports, filter);
    }

    fetched.reports
}

fn assign_report_owners(reports: &mut [OrderStatusReport], state: &OcmState) {
    for report in reports {
        assign_report_owner(&mut report.client_order_id, report.venue_order_id, state);
    }
}

fn assign_report_owner(
    client_order_id: &mut Option<ClientOrderId>,
    venue_order_id: VenueOrderId,
    state: &OcmState,
) {
    if let Some(resolution) = state.resolve_order_owner(
        client_order_id.as_ref().map(ClientOrderId::as_str),
        venue_order_id.as_str(),
    ) {
        *client_order_id = resolution.client_order_id();
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "report context and stream session state remain explicit at the HTTP boundary"
)]
async fn fetch_order_status_reports_snapshot_http(
    http_client: &Arc<BetfairHttpClient>,
    account_id: AccountId,
    ts_init: UnixNanos,
    market_ids: Option<Vec<String>>,
    open_only: bool,
    ocm_state: &Arc<Mutex<OcmState>>,
    stream_session: StreamSession<'_>,
    session_refresh: &mut SessionRefresh,
) -> anyhow::Result<FetchedOrderStatusReports> {
    let order_projection = if open_only {
        Some(OrderProjection::Executable)
    } else {
        Some(OrderProjection::All)
    };

    let market_id_batches = list_current_orders_market_id_batches(market_ids.clone());
    let merge_batches = market_id_batches.len() > 1;

    let queries = market_id_batches
        .into_iter()
        .map(|market_ids| list_current_orders_filter_markets(market_ids, order_projection))
        .collect();

    let mut orders = Vec::new();
    let mut indexes = AHashMap::new();
    fetch_order_status_pages_http(
        http_client,
        queries,
        &mut orders,
        &mut indexes,
        stream_session,
        session_refresh,
    )
    .await?;

    let mut ambiguous_replaces = ocm_state.lock().pending_replace_reconciliation_ids();

    if open_only {
        let bsp_market_ids = fetch_bsp_market_ids_http(
            http_client,
            market_ids.clone(),
            stream_session,
            session_refresh,
        )
        .await?;

        let queries = bsp_market_ids
            .chunks(MAX_LIST_CURRENT_ORDERS_MARKET_IDS)
            .map(|market_ids| {
                list_current_orders_filter_markets(
                    Some(market_ids.to_vec()),
                    Some(OrderProjection::All),
                )
            })
            .collect();

        fetch_order_status_pages_http(
            http_client,
            queries,
            &mut orders,
            &mut indexes,
            stream_session,
            session_refresh,
        )
        .await?;

        let discovered_bet_ids: AHashSet<_> = indexes.keys().cloned().collect();
        let (bet_ids, customer_order_refs) =
            order_status_supplemental_ids(&orders, &ocm_state.lock());
        let mut queried_customer_order_refs = customer_order_refs.clone();
        let queries = list_current_orders_supplemental_queries(
            bet_ids.difference(&discovered_bet_ids).cloned().collect(),
            customer_order_refs.into_keys().collect(),
        );
        fetch_order_status_pages_http(
            http_client,
            queries,
            &mut orders,
            &mut indexes,
            stream_session,
            session_refresh,
        )
        .await?;

        loop {
            let (required_bet_ids, pending_customer_order_refs) = {
                let state = ocm_state.lock();
                ambiguous_replaces = state.pending_replace_reconciliation_ids();
                order_status_supplemental_ids(&orders, &state)
            };

            let missing: AHashSet<String> = required_bet_ids
                .into_iter()
                .filter(|bet_id| !indexes.contains_key(bet_id))
                .collect();

            let customer_order_refs: AHashSet<_> = pending_customer_order_refs
                .iter()
                .filter(|&(customer_order_ref, bet_ids)| {
                    queried_customer_order_refs.get(customer_order_ref) != Some(bet_ids)
                })
                .map(|(customer_order_ref, _)| customer_order_ref.clone())
                .collect();

            if missing.is_empty() && customer_order_refs.is_empty() {
                break;
            }

            let before = indexes.len();
            queried_customer_order_refs.extend(pending_customer_order_refs);
            let queries = list_current_orders_supplemental_queries(missing, customer_order_refs);
            fetch_order_status_pages_http(
                http_client,
                queries,
                &mut orders,
                &mut indexes,
                stream_session,
                session_refresh,
            )
            .await?;

            if indexes.len() == before {
                let (required_bet_ids, _) =
                    order_status_supplemental_ids(&orders, &ocm_state.lock());

                if let Some(bet_id) = required_bet_ids
                    .iter()
                    .find(|bet_id| !indexes.contains_key(*bet_id))
                {
                    anyhow::bail!("Missing Betfair order history for tracked Bet ID {bet_id}");
                }
            }
        }

        if let Some(market_ids) = market_ids {
            orders.retain(|order| {
                discovered_bet_ids.contains(&order.bet_id) || market_ids.contains(&order.market_id)
            });
        }
    }

    let mut reports = Vec::with_capacity(orders.len());
    let mut active_quantities = AHashMap::new();
    let mut voided_quantities = AHashMap::new();

    for order in &orders {
        let report = parse_current_order_report(order, account_id, ts_init).map_err(|e| {
            anyhow::anyhow!("Failed to parse order report for {}: {e}", order.bet_id)
        })?;

        let active_quantity = current_order_active_quantity(order).map_err(|e| {
            anyhow::anyhow!("Failed to parse active quantity for {}: {e}", order.bet_id)
        })?;
        let voided_quantity = parse_betfair_quantity(order.size_voided.unwrap_or(Decimal::ZERO))
            .map_err(|e| {
                anyhow::anyhow!("Failed to parse voided quantity for {}: {e}", order.bet_id)
            })?;

        active_quantities.insert(order.bet_id.clone(), active_quantity);
        voided_quantities.insert(order.bet_id.clone(), voided_quantity);
        reports.push(report);
    }

    if merge_batches {
        reports.sort_by_key(|report| (report.ts_accepted, report.venue_order_id));
    }

    Ok(FetchedOrderStatusReports {
        orders,
        reports,
        active_quantities,
        voided_quantities,
        ambiguous_replaces,
    })
}

fn order_status_supplemental_ids(
    orders: &[CurrentOrderSummary],
    state: &OcmState,
) -> (AHashSet<String>, AHashMap<String, AHashSet<String>>) {
    let client_order_ids = orders
        .iter()
        .filter_map(|order| {
            state
                .resolve_order_owner(order.customer_order_ref.as_deref(), &order.bet_id)
                .and_then(CustomerOrderRefResolution::client_order_id)
                .or_else(|| state.client_order_id_by_venue_order_id(&order.bet_id))
        })
        .collect();

    state.order_status_supplemental_ids(client_order_ids)
}

fn list_current_orders_supplemental_queries(
    bet_ids: AHashSet<String>,
    customer_order_refs: AHashSet<String>,
) -> Vec<ListCurrentOrdersParams> {
    let mut bet_ids: Vec<_> = bet_ids.into_iter().collect();
    bet_ids.sort();
    let mut customer_order_refs: Vec<_> = customer_order_refs.into_iter().collect();
    customer_order_refs.sort();
    let mut queries = Vec::new();

    for batch in bet_ids.chunks(MAX_LIST_CURRENT_ORDERS_MARKET_IDS) {
        let mut params = list_current_orders_filter_bet_id(batch[0].clone());
        params.bet_ids = Some(batch.to_vec());
        params.order_projection = Some(OrderProjection::All);
        queries.push(params);
    }

    for customer_order_ref in customer_order_refs {
        let mut params = list_current_orders_filter_ref(customer_order_ref);
        params.order_projection = Some(OrderProjection::All);
        queries.push(params);
    }

    queries
}

#[derive(serde::Deserialize)]
struct BspEvent {
    event: Event,
}

async fn fetch_bsp_market_ids_http(
    http_client: &Arc<BetfairHttpClient>,
    market_ids: Option<Vec<String>>,
    stream_session: StreamSession<'_>,
    session_refresh: &mut SessionRefresh,
) -> anyhow::Result<Vec<String>> {
    const CATALOGUE_LIMIT: u32 = 1000;

    let filter = MarketFilter {
        bsp_only: Some(true),
        with_orders: Some(vec![BetfairOrderStatus::ExecutionComplete.to_string()]),
        ..Default::default()
    };

    let filters = if let Some(market_ids) = market_ids {
        market_ids
            .chunks(MAX_LIST_CURRENT_ORDERS_MARKET_IDS)
            .map(|market_ids| MarketFilter {
                market_ids: Some(market_ids.to_vec()),
                ..filter.clone()
            })
            .collect::<Vec<_>>()
    } else {
        let events: Vec<BspEvent> = send_betting_with_retry(
            http_client,
            METHOD_LIST_EVENTS,
            &serde_json::json!({"filter": filter}),
            stream_session,
            session_refresh,
        )
        .await?;
        events
            .into_iter()
            .map(|event| {
                let event_id = event.event.id.ok_or_else(|| {
                    anyhow::anyhow!("Betfair BSP event discovery returned an event without an ID")
                })?;

                Ok(MarketFilter {
                    event_ids: Some(vec![event_id]),
                    ..filter.clone()
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?
    };

    let mut bsp_market_ids = AHashSet::new();

    for filter in filters {
        let market_scoped = filter.market_ids.is_some();

        let params = ListMarketCatalogueParams {
            filter,
            market_projection: None,
            sort: None,
            max_results: Some(CATALOGUE_LIMIT),
            locale: None,
        };

        let catalogues: Vec<MarketCatalogue> = send_betting_with_retry(
            http_client,
            METHOD_LIST_MARKET_CATALOGUE,
            &params,
            stream_session,
            session_refresh,
        )
        .await?;
        anyhow::ensure!(
            market_scoped || catalogues.len() < CATALOGUE_LIMIT as usize,
            "Betfair BSP market discovery reached the catalogue limit for event {:?}",
            params.filter.event_ids,
        );
        bsp_market_ids.extend(catalogues.into_iter().map(|market| market.market_id));
    }

    let mut bsp_market_ids: Vec<_> = bsp_market_ids.into_iter().collect();
    bsp_market_ids.sort_unstable();
    Ok(bsp_market_ids)
}

async fn fetch_order_status_pages_http(
    http_client: &Arc<BetfairHttpClient>,
    queries: Vec<ListCurrentOrdersParams>,
    orders: &mut Vec<CurrentOrderSummary>,
    indexes: &mut AHashMap<String, usize>,
    stream_session: StreamSession<'_>,
    session_refresh: &mut SessionRefresh,
) -> anyhow::Result<()> {
    for mut params in queries {
        let mut from_record = 0;

        loop {
            params.from_record = (from_record > 0).then_some(from_record);
            let response = list_current_orders_with_retry(
                http_client,
                &params,
                stream_session,
                session_refresh,
            )
            .await?;
            let page_size = response.current_orders.len() as u32;
            if response.more_available && page_size == 0 {
                anyhow::bail!("listCurrentOrders returned an empty page with moreAvailable=true");
            }

            for order in response.current_orders {
                if let Some(&index) = indexes.get(&order.bet_id) {
                    orders[index] = order;
                } else {
                    indexes.insert(order.bet_id.clone(), orders.len());
                    orders.push(order);
                }
            }

            if !response.more_available {
                break;
            }

            from_record += page_size;
        }
    }

    Ok(())
}

fn resolve_pending_modifies_in_state(
    reports: &mut Vec<OrderStatusReport>,
    active_quantities: &AHashMap<String, Quantity>,
    voided_quantities: &AHashMap<String, Quantity>,
    state: &mut OcmState,
    emitter: &ExecutionEventEmitter,
    eligible_replaces: Option<&AHashMap<(ClientOrderId, String), UUID4>>,
) -> Vec<OrderEventAny> {
    let mut updates = Vec::new();
    let replaced_fills = replaced_leg_fills_from_reports(reports, voided_quantities, state);

    let mut resolved_bet_ids = AHashSet::new();

    for report in reports.iter_mut() {
        let bet_id = report.venue_order_id.to_string();

        if let Some(quantity) = state.reduced_quantity(&bet_id) {
            report.quantity = quantity;
        }

        let Some((client_order_id, strategy_id)) = report_correlation(state, report) else {
            continue;
        };

        if let Some((update, old_bet_id)) =
            resolve_pending_replace_report(report, state, emitter, client_order_id, strategy_id)
        {
            updates.push(update);

            if report.order_status.is_closed() {
                resolved_bet_ids.insert(old_bet_id);
            } else {
                resolved_bet_ids.insert(bet_id);
            }
            continue;
        }

        if let Some(quantity) = resolve_pending_reduction_from_reconciliation(
            state,
            active_quantities,
            &client_order_id,
            &bet_id,
            replaced_fills
                .get(&client_order_id)
                .map_or(Quantity::default(), |fills| fills.matched),
            replaced_fills
                .get(&client_order_id)
                .map_or(Quantity::default(), |fills| fills.voided),
        ) {
            report.quantity = quantity;
            if report.order_status.is_closed() {
                state.retain_terminal_order(client_order_id, &bet_id);
            } else {
                updates.push(make_reconciled_update(
                    emitter,
                    report,
                    client_order_id,
                    strategy_id,
                    quantity,
                    None,
                ));
                resolved_bet_ids.insert(bet_id);
            }
            continue;
        }

        if report.order_status.is_closed() {
            state.retain_terminal_order(client_order_id, &bet_id);
        }
    }

    updates.extend(resolve_ambiguous_replaces(
        reports,
        state,
        emitter,
        eligible_replaces,
    ));

    accumulate_replaced_leg_fills(reports, voided_quantities, state);

    reports.retain(|report| {
        let bet_id = report.venue_order_id.as_str();
        !state.should_suppress_replaced_report(bet_id) && !resolved_bet_ids.contains(bet_id)
    });

    updates
}

fn resolve_ambiguous_replaces(
    reports: &[OrderStatusReport],
    state: &mut OcmState,
    emitter: &ExecutionEventEmitter,
    eligible_replaces: Option<&AHashMap<(ClientOrderId, String), UUID4>>,
) -> Vec<OrderEventAny> {
    let mut updates = Vec::new();
    let current_replace_ids = eligible_replaces.map(|_| state.pending_replace_reconciliation_ids());

    let non_actionable_replaces = reports
        .iter()
        .filter_map(|report| {
            let bet_id = report.venue_order_id.to_string();
            let (client_order_id, strategy_id) = report_correlation(state, report)?;

            if let Some(eligible_replaces) = eligible_replaces {
                let key = (client_order_id, bet_id.clone());
                let current_id = current_replace_ids
                    .as_ref()
                    .and_then(|ids| ids.get(&key))
                    .copied();

                if current_id.is_none() || current_id != eligible_replaces.get(&key).copied() {
                    return None;
                }
            }

            state
                .pending_replace_awaits_reconciliation(&client_order_id, &bet_id)
                .then_some((client_order_id, strategy_id, bet_id, report))
        })
        .collect::<Vec<_>>();

    for (client_order_id, strategy_id, bet_id, report) in non_actionable_replaces {
        if report.order_status.is_closed() {
            if report.client_order_id == Some(client_order_id) {
                state.take_pending_replace(client_order_id, &bet_id);
            }

            state.retain_terminal_order(client_order_id, &bet_id);
            continue;
        }

        state.take_pending_replace(client_order_id, &bet_id);
        state.mark_order_active(&client_order_id, &bet_id);
        updates.push(OrderEventAny::ModifyRejected(OrderModifyRejected::new(
            emitter.trader_id(),
            strategy_id,
            report.instrument_id,
            client_order_id,
            Ustr::from("Original bet remained executable after ambiguous replace"),
            UUID4::new(),
            report.ts_last,
            report.ts_init,
            true,
            Some(report.venue_order_id),
            Some(emitter.account_id()),
            None,
        )));
    }

    updates
}

fn report_correlation(
    state: &OcmState,
    report: &OrderStatusReport,
) -> Option<(ClientOrderId, StrategyId)> {
    let client_order_id = report
        .client_order_id
        .or_else(|| state.client_order_id_by_venue_order_id(report.venue_order_id.as_str()))?;
    let strategy_id = state.order_strategy_id(&client_order_id)?;
    Some((client_order_id, strategy_id))
}

#[derive(Default)]
struct ReplacedLegFills {
    matched: Quantity,
    voided: Quantity,
    notional: Option<Decimal>,
}

impl ReplacedLegFills {
    fn accumulate(&mut self, matched: Quantity, avg_px: Option<Decimal>) {
        if matched.is_zero() {
            return;
        }

        let notional = match (self.notional, avg_px) {
            (Some(notional), Some(avg_px)) => Some(notional + matched.as_decimal() * avg_px),
            // A leg with no average price leaves the weighted average unknown for
            // the whole history; only a first leg can initialize the notional.
            (None, Some(avg_px)) if self.matched.is_zero() => Some(matched.as_decimal() * avg_px),
            _ => None,
        };

        self.matched = self.matched + matched;
        self.notional = notional;
    }

    fn accumulate_voided(&mut self, voided: Quantity) {
        self.voided = self.voided + voided;
    }

    fn fold(self, report: &mut OrderStatusReport, quantity_already_logical: bool) {
        if self.matched.is_zero() && self.voided.is_zero() {
            return;
        }

        // A confirmed reduction on the successor already stores the logical
        // quantity, which includes every replaced leg's matched and voided size.
        if !quantity_already_logical {
            report.quantity = report.quantity + self.matched + self.voided;
        }

        let mut totals = self;
        totals.accumulate(report.filled_qty, report.avg_px);
        report.filled_qty = totals.matched;
        report.avg_px = totals
            .notional
            .map(|notional| notional / totals.matched.as_decimal());
        // An executable bet with cumulative matched quantity is partially
        // filled; the engine's Accepted branch applies no fills.
        if report.order_status == OrderStatus::Accepted && !report.filled_qty.is_zero() {
            report.order_status = OrderStatus::PartiallyFilled;
        }
    }
}

/// Accumulates matched and voided quantity from replaced Bet legs into their successor's report.
///
/// A price replacement reports each leg's matched quantity separately, so the
/// successor's per-bet totals would read as a fill decrease at the engine. Folding
/// the replaced legs into the current Bet's report reconciles the full history.
fn accumulate_replaced_leg_fills(
    reports: &mut [OrderStatusReport],
    voided_quantities: &AHashMap<String, Quantity>,
    state: &OcmState,
) {
    let mut successor_indexes: AHashMap<ClientOrderId, usize> = AHashMap::new();

    for (index, report) in reports.iter().enumerate() {
        let Some((client_order_id, _)) = report_correlation(state, report) else {
            continue;
        };

        if state.is_current_venue_order_id(&client_order_id, report.venue_order_id.as_str()) {
            successor_indexes.insert(client_order_id, index);
        }
    }

    let replaced_fills = replaced_leg_fills_from_reports(reports, voided_quantities, state);

    for (client_order_id, fills) in replaced_fills {
        let Some(&index) = successor_indexes.get(&client_order_id) else {
            continue;
        };

        let bet_id = reports[index].venue_order_id.as_str().to_string();
        let quantity_already_logical = state.reduced_quantity(&bet_id).is_some();
        fills.fold(&mut reports[index], quantity_already_logical);
    }
}

fn replaced_leg_fills_from_reports(
    reports: &[OrderStatusReport],
    voided_quantities: &AHashMap<String, Quantity>,
    state: &OcmState,
) -> AHashMap<ClientOrderId, ReplacedLegFills> {
    let mut fills: AHashMap<ClientOrderId, ReplacedLegFills> = AHashMap::new();

    for report in reports {
        let bet_id = report.venue_order_id.as_str();
        if !state.replaced_venue_order_ids.contains(bet_id) {
            continue;
        }

        if let Some((client_order_id, _)) = report_correlation(state, report) {
            let entry = fills.entry(client_order_id).or_default();
            entry.accumulate(report.filled_qty, report.avg_px);
            if let Some(leg_voided) = voided_quantities.get(bet_id).copied() {
                entry.accumulate_voided(leg_voided);
            }
        }
    }

    fills
}

fn replaced_leg_fills_from_candidates(
    candidates: &[CurrentOrderSummary],
    successor: &CurrentOrderSummary,
    state: &OcmState,
) -> ReplacedLegFills {
    let mut fills = ReplacedLegFills::default();

    // An ambiguous customer order ref cannot attribute legs to this order.
    let Some(owner_client_order_id) = state
        .resolve_order_owner(successor.customer_order_ref.as_deref(), &successor.bet_id)
        .and_then(CustomerOrderRefResolution::client_order_id)
    else {
        return fills;
    };

    for candidate in candidates {
        if candidate.bet_id == successor.bet_id
            || !state.replaced_venue_order_ids.contains(&candidate.bet_id)
        {
            continue;
        }

        let resolves_to_owner = state
            .resolve_order_owner(candidate.customer_order_ref.as_deref(), &candidate.bet_id)
            .and_then(CustomerOrderRefResolution::client_order_id)
            .is_some_and(|client_order_id| client_order_id == owner_client_order_id);

        if !resolves_to_owner {
            continue;
        }

        let matched = candidate.size_matched.unwrap_or(Decimal::ZERO);
        match parse_betfair_quantity(matched) {
            Ok(matched) => fills.accumulate(matched, candidate.average_price_matched),
            Err(e) => {
                log::warn!(
                    "Skipping replaced leg {} with unparsable matched quantity {matched}: {e}",
                    candidate.bet_id,
                );
            }
        }

        let voided = candidate.size_voided.unwrap_or(Decimal::ZERO);
        match parse_betfair_quantity(voided) {
            Ok(voided) => fills.accumulate_voided(voided),
            Err(e) => {
                log::warn!(
                    "Skipping replaced leg {} with unparsable voided quantity {voided}: {e}",
                    candidate.bet_id,
                );
            }
        }
    }

    fills
}

fn resolve_query_order_report(
    order: &CurrentOrderSummary,
    report: &mut OrderStatusReport,
    fallback_client_order_id: ClientOrderId,
    state: &mut OcmState,
    emitter: &ExecutionEventEmitter,
) -> Option<OrderEventAny> {
    let owner = state.resolve_order_owner(
        order.customer_order_ref.as_deref(),
        report.venue_order_id.as_str(),
    );

    if let Some(owner) = owner {
        report.client_order_id = owner.client_order_id();
    }

    let update = report_correlation(state, report).and_then(|(client_order_id, strategy_id)| {
        resolve_pending_replace_report(report, state, emitter, client_order_id, strategy_id)
            .map(|(update, _)| update)
    });

    if report.client_order_id.is_none() && owner != Some(CustomerOrderRefResolution::Ambiguous) {
        report.client_order_id = Some(fallback_client_order_id);
    }
    update
}

fn resolve_pending_replace_report(
    report: &OrderStatusReport,
    state: &mut OcmState,
    emitter: &ExecutionEventEmitter,
    client_order_id: ClientOrderId,
    strategy_id: StrategyId,
) -> Option<(OrderEventAny, String)> {
    let bet_id = report.venue_order_id.to_string();
    let (quantity, old_bet_id) =
        state.promote_pending_replace(&client_order_id, &bet_id, report.quantity)?;

    // The report keeps its per-bet quantity; `accumulate_replaced_leg_fills`
    // folds the replacement history into the totals the engine reconciles.
    if report.order_status.is_closed() {
        state.retain_terminal_order(client_order_id, &bet_id);
    }

    let update = make_reconciled_update(
        emitter,
        report,
        client_order_id,
        strategy_id,
        quantity,
        report.price,
    );
    Some((update, old_bet_id))
}

fn resolve_pending_reduction_from_reconciliation(
    state: &mut OcmState,
    active_quantities: &AHashMap<String, Quantity>,
    client_order_id: &ClientOrderId,
    bet_id: &str,
    replaced_matched: Quantity,
    replaced_voided: Quantity,
) -> Option<Quantity> {
    let active_quantity =
        active_quantities.get(bet_id).copied()? + replaced_matched + replaced_voided;
    state.confirm_pending_reduction(client_order_id, bet_id, active_quantity)
}

fn make_reconciled_update(
    emitter: &ExecutionEventEmitter,
    report: &OrderStatusReport,
    client_order_id: ClientOrderId,
    strategy_id: StrategyId,
    quantity: Quantity,
    price: Option<Price>,
) -> OrderEventAny {
    let updated = OrderUpdated::new(
        emitter.trader_id(),
        strategy_id,
        report.instrument_id,
        client_order_id,
        quantity,
        UUID4::new(),
        report.ts_last,
        report.ts_init,
        true,
        Some(report.venue_order_id),
        Some(report.account_id),
        price,
        None,
        None,
        false,
        None,
    );
    OrderEventAny::Updated(updated)
}

fn current_order_active_quantity(order: &CurrentOrderSummary) -> anyhow::Result<Quantity> {
    let active = order.size_matched.unwrap_or(Decimal::ZERO)
        + order.size_remaining.unwrap_or(Decimal::ZERO)
        + order.size_voided.unwrap_or(Decimal::ZERO);
    parse_betfair_quantity(active)
}

/// Paginates `list_current_orders` into `FillReport`s without touching the
/// engine cache, so it is callable from any tokio task.
#[expect(
    clippy::too_many_arguments,
    reason = "report context and session refresh state remain explicit at the HTTP boundary"
)]
async fn fetch_fill_reports_http(
    http_client: &Arc<BetfairHttpClient>,
    account_id: AccountId,
    currency: Currency,
    ts_init: UnixNanos,
    market_ids: Option<Vec<String>>,
    date_range: Option<TimeRange>,
    filter: Option<&GenerateFillReports>,
    ocm_state: &Arc<Mutex<OcmState>>,
    stream_session: StreamSession<'_>,
    session_refresh: &mut SessionRefresh,
) -> anyhow::Result<Vec<FillReport>> {
    let mut orders = fetch_fill_orders_http(
        http_client,
        market_ids,
        date_range,
        stream_session,
        session_refresh,
    )
    .await?;

    if let Some(filter) = filter {
        retain_fill_orders(&mut orders, filter);
    }

    finish_fill_reports(&orders, ocm_state, account_id, currency, ts_init)
}

fn fill_report_date_range(filter: &GenerateFillReports) -> Option<TimeRange> {
    (filter.start.is_some() || filter.end.is_some()).then(|| TimeRange {
        from: filter.start.map(|start| start.to_rfc3339()),
        to: filter.end.map(|end| end.to_rfc3339()),
    })
}

fn retain_fill_orders(orders: &mut Vec<CurrentOrderSummary>, filter: &GenerateFillReports) {
    orders.retain(|order| {
        filter
            .venue_order_id
            .is_none_or(|venue_order_id| venue_order_id.as_str() == order.bet_id)
            && filter.instrument_id.is_none_or(|instrument_id| {
                make_instrument_id(&order.market_id, order.selection_id, order.handicap)
                    == instrument_id
            })
    });
}

fn finish_fill_reports(
    orders: &[CurrentOrderSummary],
    ocm_state: &Arc<Mutex<OcmState>>,
    account_id: AccountId,
    currency: Currency,
    ts_init: UnixNanos,
) -> anyhow::Result<Vec<FillReport>> {
    let mut state = ocm_state.lock();
    let mut fill_tracker = state.fill_tracker.clone();
    let mut reports =
        build_incremental_fill_reports(orders, &mut fill_tracker, account_id, currency, ts_init)?;
    assign_fill_report_owners(&mut reports, &state);
    state.fill_tracker = fill_tracker;
    Ok(reports)
}

fn assign_fill_report_owners(reports: &mut [FillReport], state: &OcmState) {
    for report in reports {
        assign_report_owner(&mut report.client_order_id, report.venue_order_id, state);
    }
}

async fn fetch_fill_orders_http(
    http_client: &Arc<BetfairHttpClient>,
    market_ids: Option<Vec<String>>,
    date_range: Option<TimeRange>,
    stream_session: StreamSession<'_>,
    session_refresh: &mut SessionRefresh,
) -> anyhow::Result<Vec<CurrentOrderSummary>> {
    let mut orders = Vec::new();
    let market_id_batches = list_current_orders_market_id_batches(market_ids);
    let merge_batches = market_id_batches.len() > 1;

    for market_ids in market_id_batches {
        let mut from_record: u32 = 0;

        loop {
            let params = ListCurrentOrdersParams {
                bet_ids: None,
                market_ids: market_ids.clone(),
                order_projection: Some(OrderProjection::All),
                customer_order_refs: None,
                customer_strategy_refs: None,
                date_range: date_range.clone(),
                order_by: Some(OrderBy::ByMatchTime),
                sort_dir: Some(SortDir::EarliestToLatest),
                from_record: (from_record > 0).then_some(from_record),
                record_count: None,
            };

            let response = list_current_orders_with_retry(
                http_client,
                &params,
                stream_session,
                session_refresh,
            )
            .await?;
            let page_size = response.current_orders.len() as u32;

            if response.more_available && page_size == 0 {
                anyhow::bail!("listCurrentOrders returned an empty page with moreAvailable=true");
            }

            orders.extend(response.current_orders);

            if !response.more_available {
                break;
            }

            from_record += page_size;
        }
    }

    if merge_batches {
        orders.sort_by_cached_key(current_order_match_sort_key);
    }

    Ok(orders)
}

const MAX_LIST_CURRENT_ORDERS_MARKET_IDS: usize = 250;

fn list_current_orders_filter_markets(
    market_ids: Option<Vec<String>>,
    order_projection: Option<OrderProjection>,
) -> ListCurrentOrdersParams {
    ListCurrentOrdersParams {
        bet_ids: None,
        market_ids,
        order_projection,
        customer_order_refs: None,
        customer_strategy_refs: None,
        date_range: None,
        order_by: None,
        sort_dir: None,
        from_record: None,
        record_count: None,
    }
}

fn list_current_orders_market_id_batches(
    market_ids: Option<Vec<String>>,
) -> Vec<Option<Vec<String>>> {
    match market_ids {
        Some(ids) if ids.len() > MAX_LIST_CURRENT_ORDERS_MARKET_IDS => ids
            .chunks(MAX_LIST_CURRENT_ORDERS_MARKET_IDS)
            .map(|chunk| Some(chunk.to_vec()))
            .collect(),
        ids => vec![ids],
    }
}

fn current_order_match_sort_key(
    order: &CurrentOrderSummary,
) -> (Option<UnixNanos>, Option<UnixNanos>, String) {
    let matched = order
        .matched_date
        .as_deref()
        .and_then(|date| parse_betfair_timestamp(date).ok());
    let placed = parse_betfair_timestamp(&order.placed_date).ok();
    (matched, placed, order.bet_id.clone())
}

fn build_incremental_fill_reports(
    orders: &[CurrentOrderSummary],
    fill_tracker: &mut FillTracker,
    account_id: AccountId,
    currency: Currency,
    ts_init: UnixNanos,
) -> anyhow::Result<Vec<FillReport>> {
    let mut reports = Vec::new();

    for order in orders {
        let size_matched = order.size_matched.unwrap_or(Decimal::ZERO);
        let size_voided = order.size_voided.unwrap_or(Decimal::ZERO);
        let gross_matched = size_matched + size_voided;
        if gross_matched == Decimal::ZERO {
            continue;
        }

        parse_betfair_timestamp(&order.placed_date).map_err(|e| {
            anyhow::anyhow!("Failed to parse fill report for {}: {e}", order.bet_id)
        })?;

        if fill_tracker.has_pending_price_restatement(
            &order.bet_id,
            size_matched,
            size_voided,
            order.average_price_matched,
        ) {
            continue;
        }

        let has_applied_fill_lots = fill_tracker.has_fill_lots(&order.bet_id);
        let cumulative = if has_applied_fill_lots {
            gross_matched
        } else {
            size_matched
        };
        let incremental_fill = if has_applied_fill_lots && size_voided > Decimal::ZERO {
            fill_tracker.advance_cumulative_fill_with_voids(
                &order.bet_id,
                cumulative,
                size_voided,
                order.average_price_matched,
                order.price_size.price,
            )
        } else {
            fill_tracker.advance_cumulative_fill(
                &order.bet_id,
                cumulative,
                order.average_price_matched,
                order.price_size.price,
            )
        };

        if !has_applied_fill_lots {
            if incremental_fill.is_some() {
                fill_tracker.sync_order(
                    &order.bet_id,
                    gross_matched,
                    order.average_price_matched.unwrap_or(Decimal::ZERO),
                );
            }

            fill_tracker.sync_voided_qty(&order.bet_id, size_voided);
        }

        let Some((trade_id, last_qty, last_px)) = incremental_fill else {
            continue;
        };

        let report = parse_current_order_fill_report(
            order, account_id, currency, trade_id, last_qty, last_px, ts_init,
        )
        .map_err(|e| anyhow::anyhow!("Failed to parse fill report for {}: {e}", order.bet_id))?;
        reports.push(report);
    }

    Ok(reports)
}

struct MassStatusSnapshot {
    client_id: ClientId,
    account_id: AccountId,
    currency: Currency,
    ts_init: UnixNanos,
    order_reports: Vec<OrderStatusReport>,
    active_quantities: AHashMap<String, Quantity>,
    voided_quantities: AHashMap<String, Quantity>,
    fill_orders: Vec<CurrentOrderSummary>,
    account_state: Option<AccountState>,
}

impl MassStatusSnapshot {
    fn reconcile_queued_untracked_fills(
        &mut self,
        state: &OcmState,
        cache: &Cache,
    ) -> anyhow::Result<Vec<FillReport>> {
        let mut fills = Vec::new();
        let mut stale_orders = AHashSet::new();

        for order in &self.fill_orders {
            let mut lots = state
                .fill_tracker
                .untracked_fill_lots(&order.bet_id)
                .peekable();

            if lots.peek().is_none() {
                continue;
            }

            let venue_order_id = VenueOrderId::from(order.bet_id.as_str());
            let cached_order = cache
                .client_order_id(&venue_order_id)
                .and_then(|id| cache.order(id));
            let applied: AHashSet<_> = cached_order
                .as_ref()
                .into_iter()
                .flat_map(|order| order.trade_ids())
                .copied()
                .collect();
            let mut pending = lots.filter(|(id, ..)| !applied.contains(id)).peekable();
            if pending.peek().is_none() {
                continue;
            }

            let gross_matched =
                order.size_matched.unwrap_or_default() + order.size_voided.unwrap_or_default();

            if normalize_betfair_quantity(gross_matched)
                < state.fill_tracker.gross_matched(&order.bet_id)
            {
                stale_orders.insert(venue_order_id);

                if cached_order.is_none() {
                    continue;
                }
            }

            let owner =
                state.resolve_order_owner(order.customer_order_ref.as_deref(), &order.bet_id);

            for (trade_id, quantity, price, ts_event) in pending {
                let mut fill = parse_current_order_fill_report(
                    order,
                    self.account_id,
                    self.currency,
                    trade_id,
                    parse_betfair_quantity(quantity)?,
                    price,
                    self.ts_init,
                )?;

                if let Some(owner) = owner {
                    fill.client_order_id = owner.client_order_id();
                }

                fill.ts_event = ts_event;
                fills.push(fill);
            }
        }

        self.order_reports
            .retain(|report| !stale_orders.contains(&report.venue_order_id));
        self.fill_orders
            .retain(|order| !stale_orders.contains(&VenueOrderId::from(order.bet_id.as_str())));
        Ok(fills)
    }

    fn build(
        self,
        state: &mut OcmState,
        emitter: &ExecutionEventEmitter,
    ) -> anyhow::Result<(ExecutionMassStatus, Vec<OrderEventAny>)> {
        self.build_with_fills(state, emitter, Vec::new())
    }

    fn build_with_fills(
        self,
        state: &mut OcmState,
        emitter: &ExecutionEventEmitter,
        mut fills: Vec<FillReport>,
    ) -> anyhow::Result<(ExecutionMassStatus, Vec<OrderEventAny>)> {
        let mut order_reports = self.order_reports;

        let updates = resolve_pending_modifies_in_state(
            &mut order_reports,
            &self.active_quantities,
            &self.voided_quantities,
            state,
            emitter,
            None,
        );

        let mut fill_reports = build_incremental_fill_reports(
            &self.fill_orders,
            &mut state.fill_tracker,
            self.account_id,
            self.currency,
            self.ts_init,
        )?;
        assign_fill_report_owners(&mut fill_reports, state);
        fills.extend(fill_reports);

        let mut mass_status = ExecutionMassStatus::new(
            self.client_id,
            self.account_id,
            *BETFAIR_VENUE,
            self.ts_init,
            None,
        );
        mass_status.add_order_reports(order_reports);
        mass_status.add_fill_reports(fills);
        Ok((mass_status, updates))
    }
}

fn retain_snapshot_fill_orders(
    orders: &mut Vec<CurrentOrderSummary>,
    start: Option<UnixNanos>,
    end: Option<UnixNanos>,
) -> anyhow::Result<()> {
    let mut eligible = Vec::with_capacity(orders.len());
    for order in orders.drain(..) {
        let Some(date) = &order.matched_date else {
            continue;
        };

        let matched = parse_betfair_timestamp(date)
            .map_err(|e| anyhow::anyhow!("Failed to parse match time for {}: {e}", order.bet_id))?;
        if start.is_none_or(|start| matched >= start) && end.is_none_or(|end| matched <= end) {
            eligible.push(order);
        }
    }

    eligible.sort_by_cached_key(current_order_match_sort_key);
    *orders = eligible;
    Ok(())
}

async fn wait_for_generation_change(
    state_rx: &mut tokio::sync::watch::Receiver<u64>,
    generation: u64,
) {
    while *state_rx.borrow_and_update() == generation {
        if state_rx.changed().await.is_err() {
            return;
        }
    }
}

/// Waits until the gate's halt state equals `expected`.
///
/// Subscribes before the first read so a transition landing between the two is
/// observed rather than missed. The generation channel is used only as an edge
/// notification; `is_halted` remains the authoritative read.
async fn wait_for_reconciliation_state(gate: &ReconciliationGate, expected: bool) {
    let mut state_rx = gate.subscribe();

    while gate.is_halted() != expected {
        if state_rx.changed().await.is_err() {
            return;
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "recovery keeps venue clients, account context, and generation inputs explicit"
)]
async fn attempt_post_reconnect_recovery(
    http_client: &Arc<BetfairHttpClient>,
    stream_client: &Arc<BetfairStreamClient>,
    app_key: &str,
    client_id: ClientId,
    account_id: AccountId,
    currency: Currency,
    clock: &'static AtomicTime,
    market_ids: Option<Vec<String>>,
    lookback_mins: u64,
    ocm_state: &Arc<Mutex<OcmState>>,
) -> anyhow::Result<MassStatusSnapshot> {
    let mut session_refresh = SessionRefresh::default();
    match http_client.keep_alive_with_token().await {
        Ok(_) => session_refresh.refreshed = true,
        Err(ref e) if e.is_login_failed() => {
            log::warn!("Session expired on reconnect, attempting re-login: {e}");
            http_client.reconnect_with_token().await?;
            session_refresh.refreshed = true;
            session_refresh.replaced = true;
        }
        Err(e) => log::warn!(
            "Keep-alive failed on reconnect; continuing recovery with the retained session: {e}",
        ),
    }

    let stream_session = StreamSession {
        client: Some(stream_client),
        app_key,
    };

    if session_refresh.refreshed {
        stream_session.publish(http_client).await;
    }

    let account_state = match http_client
        .send_accounts::<AccountFundsResponse, _>(METHOD_GET_ACCOUNT_FUNDS, serde_json::json!({}))
        .await
    {
        Ok(funds) => {
            let ts_init = clock.get_time_ns();
            match parse_account_state(&funds, account_id, currency, ts_init, ts_init) {
                Ok(state) => Some(state),
                Err(e) => {
                    log::warn!("Failed to parse account state on reconnect: {e}");
                    None
                }
            }
        }
        Err(e) => {
            log::warn!("Failed to fetch account state on reconnect: {e}");
            None
        }
    };

    let result = fetch_post_reconnect_mass_status(
        http_client,
        client_id,
        account_id,
        currency,
        clock,
        market_ids,
        lookback_mins,
        ocm_state,
        stream_session,
        &mut session_refresh,
    )
    .await;
    apply_stream_session_refresh(
        http_client.as_ref(),
        Some(stream_client),
        app_key,
        session_refresh,
    )
    .await;
    result.map(|mut result| {
        result.account_state = account_state;
        result
    })
}

/// Fetches the REST inputs for an [`ExecutionMassStatus`] over `lookback_mins` of history.
#[expect(clippy::too_many_arguments)]
async fn fetch_post_reconnect_mass_status(
    http_client: &Arc<BetfairHttpClient>,
    client_id: ClientId,
    account_id: AccountId,
    currency: Currency,
    clock: &'static AtomicTime,
    market_ids: Option<Vec<String>>,
    lookback_mins: u64,
    ocm_state: &Arc<Mutex<OcmState>>,
    stream_session: StreamSession<'_>,
    session_refresh: &mut SessionRefresh,
) -> anyhow::Result<MassStatusSnapshot> {
    let ts_now = clock.get_time_ns();
    let start = ts_now.saturating_sub(DurationNanos::try_from_mins(lookback_mins)?);

    let mut fetched_orders = fetch_order_status_reports_snapshot_http(
        http_client,
        account_id,
        ts_now,
        market_ids,
        false,
        ocm_state,
        stream_session,
        session_refresh,
    )
    .await?;
    assign_report_owners(&mut fetched_orders.reports, &ocm_state.lock());
    retain_snapshot_fill_orders(&mut fetched_orders.orders, Some(start), Some(ts_now))?;
    Ok(MassStatusSnapshot {
        client_id,
        account_id,
        currency,
        ts_init: ts_now,
        order_reports: fetched_orders.reports,
        active_quantities: fetched_orders.active_quantities,
        voided_quantities: fetched_orders.voided_quantities,
        fill_orders: fetched_orders.orders,
        account_state: None,
    })
}

fn list_current_orders_filter_bet_id(bet_id: String) -> ListCurrentOrdersParams {
    ListCurrentOrdersParams {
        bet_ids: Some(vec![bet_id]),
        market_ids: None,
        order_projection: None,
        customer_order_refs: None,
        customer_strategy_refs: None,
        date_range: None,
        order_by: None,
        sort_dir: None,
        from_record: None,
        record_count: None,
    }
}

fn list_current_orders_filter_ref(customer_order_ref: String) -> ListCurrentOrdersParams {
    ListCurrentOrdersParams {
        bet_ids: None,
        market_ids: None,
        order_projection: None,
        customer_order_refs: Some(vec![customer_order_ref]),
        customer_strategy_refs: None,
        date_range: None,
        order_by: None,
        sort_dir: None,
        from_record: None,
        record_count: None,
    }
}

fn extend_unique(
    candidates: &mut Vec<CurrentOrderSummary>,
    seen: &mut AHashSet<String>,
    orders: Vec<CurrentOrderSummary>,
) {
    for order in orders {
        if seen.insert(order.bet_id.clone()) {
            candidates.push(order);
        }
    }
}

fn select_order_for_query(
    orders: &[CurrentOrderSummary],
    expected_instrument_id: InstrumentId,
    expected_client_order_id: ClientOrderId,
    expected_venue_order_id: Option<VenueOrderId>,
) -> Option<&CurrentOrderSummary> {
    let matching: Vec<&CurrentOrderSummary> = orders
        .iter()
        .filter(|o| {
            make_instrument_id(&o.market_id, o.selection_id, o.handicap) == expected_instrument_id
        })
        .collect();

    let candidates: Vec<&CurrentOrderSummary> = if matching.is_empty() {
        // No instrument match: accept only an exact venue_order_id hit
        // (pre-existing orders without a recognizable customer_order_ref).
        // A lone foreign-instrument candidate is not enough, since a 32-char
        // customer_order_ref collision can surface a single unrelated bet.
        if let Some(vid) = expected_venue_order_id
            && let Some(order) = orders.iter().find(|o| o.bet_id == vid.as_str())
        {
            return Some(order);
        }
        log::warn!(
            "Betfair query_order returned {} orders for client_order_id={expected_client_order_id}, none matching instrument {expected_instrument_id}; skipping to avoid cross-instrument reconciliation",
            orders.len(),
        );
        return None;
    } else {
        matching
    };

    // Prefer EXECUTABLE so a live replacement wins over a cancelled
    // predecessor sharing the same customer_order_ref.
    let executable: Vec<&CurrentOrderSummary> = candidates
        .iter()
        .copied()
        .filter(|o| o.status == BetfairOrderStatus::Executable)
        .collect();

    let pool = if executable.is_empty() {
        candidates
    } else {
        executable
    };

    // Tiebreaker: most recently placed bet. Picks the replacement over the
    // predecessor even when both are already terminal by poll time.
    pool.into_iter()
        .max_by(|a, b| a.placed_date.cmp(&b.placed_date))
}

async fn list_current_orders_with_retry(
    http_client: &Arc<BetfairHttpClient>,
    params: &ListCurrentOrdersParams,
    stream_session: StreamSession<'_>,
    session_refresh: &mut SessionRefresh,
) -> anyhow::Result<CurrentOrderSummaryReport> {
    send_betting_with_retry(
        http_client,
        METHOD_LIST_CURRENT_ORDERS,
        params,
        stream_session,
        session_refresh,
    )
    .await
}

async fn send_betting_with_retry<T: serde::de::DeserializeOwned, P: serde::Serialize>(
    http_client: &Arc<BetfairHttpClient>,
    method: &str,
    params: &P,
    stream_session: StreamSession<'_>,
    session_refresh: &mut SessionRefresh,
) -> anyhow::Result<T> {
    const RATE_LIMIT_RETRY_DELAY_SECS: u64 = 5;

    match http_client.send_betting(method, params).await {
        Ok(r) => Ok(r),
        Err(e) if e.is_session_error() || e.is_rate_limit_error() => {
            if e.is_rate_limit_error() {
                log::warn!("Rate limited, retrying in {RATE_LIMIT_RETRY_DELAY_SECS}s");
                tokio::time::sleep(tokio::time::Duration::from_secs(
                    RATE_LIMIT_RETRY_DELAY_SECS,
                ))
                .await;
            } else {
                log::warn!("Session error, refreshing session");

                let refreshed = match http_client.keep_alive_with_token().await {
                    Ok(_) => Some(false),
                    Err(_) => http_client.reconnect_with_token().await.ok().map(|_| true),
                };

                if let Some(session_replaced) = refreshed {
                    session_refresh.refreshed = true;
                    session_refresh.replaced |= session_replaced;
                    stream_session.publish(http_client).await;
                }
            }
            http_client
                .send_betting(method, params)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))
        }
        Err(e) => Err(anyhow::anyhow!("{e}")),
    }
}

#[derive(Default)]
struct SessionRefresh {
    refreshed: bool,
    replaced: bool,
}

#[derive(Clone, Copy)]
struct StreamSession<'a> {
    client: Option<&'a Arc<BetfairStreamClient>>,
    app_key: &'a str,
}

impl StreamSession<'_> {
    async fn publish(self, http_client: &BetfairHttpClient) {
        let Some(client) = self.client else {
            return;
        };

        let _ = http_client
            .with_session_token(|token| {
                client.update_auth(self.app_key, token.clone());
            })
            .await;
    }
}

async fn apply_stream_session_refresh(
    http_client: &BetfairHttpClient,
    stream_client: Option<&Arc<BetfairStreamClient>>,
    app_key: &str,
    session_refresh: SessionRefresh,
) {
    if !session_refresh.refreshed {
        return;
    }
    let Some(stream_client) = stream_client else {
        return;
    };

    let _ = http_client
        .with_session_token(|token| {
            stream_client.update_auth(app_key, token.clone());
            if session_refresh.replaced {
                let _ = stream_client.request_reconnect();
            }
        })
        .await;
}

// Claims and emits the HTTP place acceptance while holding the `OcmState` lock. The OCM
// handler emits under the same lock, so a racing OCM fill cannot enqueue ahead of this
// acceptance. No-op if acceptance was already claimed.
fn emit_http_accept_if_claimed(
    ocm_state: &Arc<Mutex<OcmState>>,
    client_order_id: &ClientOrderId,
    venue_order_id: VenueOrderId,
    emit: impl FnOnce(),
) {
    let mut state = ocm_state.lock();

    if state.claim_acceptance(*client_order_id, venue_order_id) {
        emit();
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "order identity and reconciliation state remain explicit at the replace failure boundary"
)]
fn emit_replace_failure(
    ocm_state: &Arc<Mutex<OcmState>>,
    emitter: &ExecutionEventEmitter,
    clock: &AtomicTime,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    old_bet_id: &str,
    reason: &str,
    failure: &CommandFailure,
    causation_id: UUID4,
) {
    let ts_event = clock.get_time_ns();
    let old_terminal = {
        let mut state = ocm_state.lock();
        let old_terminal = state.terminal_orders.contains(old_bet_id);
        let Some(_) = state.take_pending_replace(client_order_id, old_bet_id) else {
            return;
        };

        if old_terminal {
            state.retain_terminal_order(client_order_id, old_bet_id);
        }
        old_terminal
    };

    if matches!(failure, CommandFailure::NotSent(_)) {
        emitter.emit_order_modify_denied_event(
            strategy_id,
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            reason,
            ts_event,
            Some(causation_id),
        );
    }

    if old_terminal {
        let canceled = OrderCanceled::new(
            emitter.trader_id(),
            strategy_id,
            instrument_id,
            client_order_id,
            UUID4::new(),
            ts_event,
            ts_event,
            false,
            Some(venue_order_id),
            Some(emitter.account_id()),
            None,
            Some(causation_id),
        );
        emitter.send_order_event(OrderEventAny::Canceled(canceled));
    } else if !matches!(failure, CommandFailure::NotSent(_)) {
        emitter.emit_order_modify_rejected_event(
            strategy_id,
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            reason,
            ts_event,
            Some(causation_id),
        );
    }
}

// Claims and emits a definitive HTTP rejection while holding the same state lock as OCM.
fn emit_http_reject_if_unreported(
    ocm_state: &Arc<Mutex<OcmState>>,
    client_order_id: &ClientOrderId,
    reason: &str,
    emit: impl FnOnce(),
) {
    let mut state = ocm_state.lock();

    if state.is_accepted(client_order_id) {
        log::debug!(
            "Suppressing late HTTP rejection for {client_order_id}: OCM already reported order state ({reason})"
        );
        return;
    }

    emit();
    state.remove_order_correlation(client_order_id);
}

fn order_customer_ref() -> String {
    UUID4::new().to_string().replace('-', "")
}

fn classify_http_error(error: &BetfairHttpError) -> CommandFailure {
    let reason = error.to_string();

    if error.is_order_ambiguous() {
        CommandFailure::ambiguous(reason)
    } else if matches!(
        error,
        BetfairHttpError::MissingCredentials
            | BetfairHttpError::LoginFailed { .. }
            | BetfairHttpError::JsonError(_)
            | BetfairHttpError::InvalidConfiguration(_)
    ) {
        CommandFailure::not_sent(reason)
    } else {
        CommandFailure::venue_rejected(reason)
    }
}

fn single_instruction_report<T>(reports: Option<&[T]>) -> Option<&T> {
    match reports? {
        [report] => Some(report),
        _ => None,
    }
}

fn stream_active_quantity(uo: &UnmatchedOrder) -> Option<Quantity> {
    let active = uo.sm.unwrap_or(Decimal::ZERO)
        + uo.sr.unwrap_or(Decimal::ZERO)
        + uo.sv.unwrap_or(Decimal::ZERO);
    parse_betfair_quantity(active).ok()
}

fn classify_execution_report<F>(
    status: ExecutionReportStatus,
    error_code: Option<ExecutionReportErrorCode>,
    instruction_result: Option<Result<(), CommandFailure>>,
    report_reason: F,
) -> Result<(), CommandFailure>
where
    F: FnOnce() -> String,
{
    match (status, instruction_result) {
        (ExecutionReportStatus::Timeout, _) => Err(CommandFailure::ambiguous(report_reason())),
        (ExecutionReportStatus::Failure, Some(Ok(()))) => {
            Err(CommandFailure::ambiguous(report_reason()))
        }
        (_, Some(result)) => result,
        (ExecutionReportStatus::Failure, None)
            if execution_error_is_venue_rejection(error_code) =>
        {
            Err(CommandFailure::venue_rejected(report_reason()))
        }
        (
            ExecutionReportStatus::Success
            | ExecutionReportStatus::Failure
            | ExecutionReportStatus::ProcessedWithErrors,
            None,
        ) => Err(CommandFailure::ambiguous(report_reason())),
    }
}

fn execution_error_is_venue_rejection(error_code: Option<ExecutionReportErrorCode>) -> bool {
    matches!(
        error_code,
        Some(
            ExecutionReportErrorCode::InvalidAccountState
                | ExecutionReportErrorCode::InvalidWalletStatus
                | ExecutionReportErrorCode::InsufficientFunds
                | ExecutionReportErrorCode::LossLimitExceeded
                | ExecutionReportErrorCode::MarketSuspended
                | ExecutionReportErrorCode::MarketNotOpenForBetting
                | ExecutionReportErrorCode::InvalidOrder
                | ExecutionReportErrorCode::InvalidMarketId
                | ExecutionReportErrorCode::PermissionDenied
                | ExecutionReportErrorCode::DuplicateBetids
                | ExecutionReportErrorCode::NoActionRequired
                | ExecutionReportErrorCode::RejectedByRegulator
                | ExecutionReportErrorCode::NoChasing
                | ExecutionReportErrorCode::RegulatorIsNotAvailable
                | ExecutionReportErrorCode::TooManyInstructions
                | ExecutionReportErrorCode::InvalidMarketVersion
                | ExecutionReportErrorCode::InvalidProfitRatio
                | ExecutionReportErrorCode::EventExposureLimitExceeded
                | ExecutionReportErrorCode::EventMatchedExposureLimitExceeded
                | ExecutionReportErrorCode::EventBlocked
        )
    )
}

fn classify_replace_instruction(
    report: &ReplaceInstructionReport,
    reason: String,
) -> Result<(), CommandFailure> {
    classify_instruction_report(report.status, report.error_code, false, || reason.clone())?;

    let Some(cancel) = &report.cancel_instruction_report else {
        return Err(CommandFailure::ambiguous(reason));
    };
    classify_instruction_report(cancel.status, cancel.error_code, false, || reason.clone())?;

    let Some(place) = &report.place_instruction_report else {
        return Err(CommandFailure::ambiguous(reason));
    };
    classify_instruction_report(place.status, place.error_code, false, || reason)
}

fn classify_instruction_report<F>(
    status: InstructionReportStatus,
    error_code: Option<InstructionReportErrorCode>,
    bet_taken_is_success: bool,
    reason: F,
) -> Result<(), CommandFailure>
where
    F: FnOnce() -> String,
{
    match status {
        InstructionReportStatus::Success => Ok(()),
        InstructionReportStatus::Timeout => Err(CommandFailure::ambiguous(reason())),
        InstructionReportStatus::Failure
            if error_code == Some(InstructionReportErrorCode::BetInProgress) =>
        {
            Err(CommandFailure::ambiguous(reason()))
        }
        InstructionReportStatus::Failure
            if bet_taken_is_success
                && error_code == Some(InstructionReportErrorCode::BetTakenOrLapsed) =>
        {
            Ok(())
        }
        InstructionReportStatus::Failure => Err(CommandFailure::venue_rejected(reason())),
    }
}

fn replace_cancelled_without_replacement(report: Option<&ReplaceInstructionReport>) -> bool {
    report.is_some_and(|report| {
        report.error_code == Some(InstructionReportErrorCode::CancelledNotPlaced)
            && report
                .cancel_instruction_report
                .as_ref()
                .is_some_and(|cancel| cancel.status == InstructionReportStatus::Success)
            && report
                .place_instruction_report
                .as_ref()
                .is_some_and(|place| place.status == InstructionReportStatus::Failure)
    })
}

fn format_place_instruction_reason(
    instruction_report: &PlaceInstructionReport,
    report: &PlaceExecutionReport,
) -> String {
    format_betfair_reason(
        instruction_report.error_code,
        report_fallback(report.error_code),
        "unknown error",
    )
}

fn format_cancel_instruction_reason(
    error_code: Option<InstructionReportErrorCode>,
    report_error_code: Option<ExecutionReportErrorCode>,
) -> String {
    format_betfair_reason(
        error_code,
        report_fallback(report_error_code),
        "unknown instruction error",
    )
}

fn format_replace_instruction_reason(
    instruction_report: &ReplaceInstructionReport,
    report: &ReplaceExecutionReport,
) -> String {
    let nested_reason = instruction_report
        .place_instruction_report
        .as_ref()
        .and_then(|ir| instruction_fallback(ir.error_code))
        .or_else(|| {
            instruction_report
                .cancel_instruction_report
                .as_ref()
                .and_then(|ir| instruction_fallback(ir.error_code))
        });

    format_betfair_reason(
        instruction_report.error_code,
        nested_reason.or_else(|| report_fallback(report.error_code)),
        "unknown instruction error",
    )
}

fn format_betfair_reason(
    error_code: Option<impl fmt::Debug>,
    fallback: Option<String>,
    unknown: &str,
) -> String {
    error_code
        .map(|code| format!("{code:?}"))
        .or(fallback)
        .unwrap_or_else(|| unknown.to_string())
}

fn report_fallback(error_code: Option<ExecutionReportErrorCode>) -> Option<String> {
    error_code.map(|code| format!("{code:?}"))
}

fn instruction_fallback(error_code: Option<InstructionReportErrorCode>) -> Option<String> {
    error_code.map(|code| format!("{code:?}"))
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use nautilus_common::{
        cache::Cache,
        messages::{ExecutionEvent, ExecutionReport},
    };
    use nautilus_model::{
        events::{OrderDenied, OrderSubmitted},
        identifiers::{PositionId, StrategyId, TraderId},
        instruments::{Instrument, InstrumentAny, stubs::audusd_sim},
        orders::builder::OrderTestBuilder,
        position::Position,
        types::{Money, Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::{
        common::{
            enums::SegmentType,
            testing::{load_test_json, parse_jsonrpc},
        },
        http::models::CancelInstructionReport,
        stream::messages::stream_decode,
    };

    fn validation_order_builder(order_type: OrderType) -> OrderTestBuilder {
        let mut order = OrderTestBuilder::new(order_type);
        order
            .instrument_id(InstrumentId::from("1.234567-12345-0.0.BETFAIR"))
            .quantity(Quantity::from(10));

        match order_type {
            OrderType::Limit => {
                order.price(Price::from("2.0"));
            }
            OrderType::StopMarket => {
                order.trigger_price(Price::from("2.0"));
            }
            _ => {}
        }

        order
    }

    #[rstest]
    #[case(OrderType::Limit, TimeInForce::Gtc)]
    #[case(OrderType::Market, TimeInForce::AtTheClose)]
    fn test_validate_order_accepts_supported_orders(
        #[case] order_type: OrderType,
        #[case] time_in_force: TimeInForce,
    ) {
        let order = validation_order_builder(order_type)
            .time_in_force(time_in_force)
            .build();

        assert_eq!(validate_order(&order), Ok(()));
    }

    #[rstest]
    #[case(OrderType::Market, TimeInForce::AtTheClose, true)]
    #[case(OrderType::Limit, TimeInForce::AtTheClose, true)]
    #[case(OrderType::Limit, TimeInForce::AtTheOpen, true)]
    #[case(OrderType::Limit, TimeInForce::Gtc, false)]
    fn test_is_sp_order_matches_on_close_time_in_force(
        #[case] order_type: OrderType,
        #[case] time_in_force: TimeInForce,
        #[case] expected: bool,
    ) {
        let order = validation_order_builder(order_type)
            .time_in_force(time_in_force)
            .build();

        assert_eq!(is_sp_order(&order), expected);
    }

    #[rstest]
    fn test_validate_order_denies_reduce_only() {
        let order = validation_order_builder(OrderType::Limit)
            .reduce_only(true)
            .build();

        assert_eq!(
            validate_order(&order),
            Err(OrderDeniedReason::UnsupportedReduceOnly),
        );
    }

    #[rstest]
    fn test_validate_order_denies_unsupported_order_type() {
        let order = validation_order_builder(OrderType::StopMarket).build();

        assert_eq!(
            validate_order(&order),
            Err(OrderDeniedReason::UnsupportedOrderType {
                order_type: OrderType::StopMarket,
            }),
        );
    }

    #[rstest]
    fn test_validate_order_denies_unsupported_market_time_in_force() {
        let order = validation_order_builder(OrderType::Market)
            .time_in_force(TimeInForce::Gtc)
            .build();

        assert_eq!(
            validate_order(&order),
            Err(OrderDeniedReason::UnsupportedTimeInForce(TimeInForce::Gtc)),
        );
    }

    #[rstest]
    #[case(
        ExecutionReportStatus::Success,
        None,
        Some(Ok(())),
        Ok(())
    )]
    #[case(
        ExecutionReportStatus::Success,
        None,
        None,
        Err(CommandFailure::Ambiguous("report reason".to_string()))
    )]
    #[case(
        ExecutionReportStatus::Timeout,
        None,
        Some(Err(CommandFailure::VenueRejected("instruction reason".to_string()))),
        Err(CommandFailure::Ambiguous("report reason".to_string()))
    )]
    #[case(
        ExecutionReportStatus::Failure,
        Some(ExecutionReportErrorCode::DuplicateTransaction),
        None,
        Err(CommandFailure::Ambiguous("report reason".to_string()))
    )]
    #[case(
        ExecutionReportStatus::Failure,
        Some(ExecutionReportErrorCode::MarketSuspended),
        Some(Ok(())),
        Err(CommandFailure::Ambiguous("report reason".to_string()))
    )]
    #[case(
        ExecutionReportStatus::Failure,
        Some(ExecutionReportErrorCode::MarketSuspended),
        None,
        Err(CommandFailure::VenueRejected("report reason".to_string()))
    )]
    #[case(
        ExecutionReportStatus::ProcessedWithErrors,
        None,
        None,
        Err(CommandFailure::Ambiguous("report reason".to_string()))
    )]
    #[case(
        ExecutionReportStatus::ProcessedWithErrors,
        None,
        Some(Err(CommandFailure::VenueRejected("instruction reason".to_string()))),
        Err(CommandFailure::VenueRejected("instruction reason".to_string()))
    )]
    fn test_classify_execution_report(
        #[case] status: ExecutionReportStatus,
        #[case] error_code: Option<ExecutionReportErrorCode>,
        #[case] instruction_result: Option<Result<(), CommandFailure>>,
        #[case] expected: Result<(), CommandFailure>,
    ) {
        assert_eq!(
            classify_execution_report(status, error_code, instruction_result, || {
                "report reason".to_string()
            }),
            expected,
        );
    }

    #[rstest]
    #[case(InstructionReportStatus::Success, None, false, Ok(()))]
    #[case(
        InstructionReportStatus::Timeout,
        None,
        false,
        Err(CommandFailure::Ambiguous("instruction reason".to_string()))
    )]
    #[case(
        InstructionReportStatus::Failure,
        Some(InstructionReportErrorCode::BetInProgress),
        false,
        Err(CommandFailure::Ambiguous("instruction reason".to_string()))
    )]
    #[case(
        InstructionReportStatus::Failure,
        Some(InstructionReportErrorCode::BetTakenOrLapsed),
        true,
        Ok(())
    )]
    #[case(
        InstructionReportStatus::Failure,
        Some(InstructionReportErrorCode::BetTakenOrLapsed),
        false,
        Err(CommandFailure::VenueRejected("instruction reason".to_string()))
    )]
    #[case(
        InstructionReportStatus::Failure,
        Some(InstructionReportErrorCode::ErrorInOrder),
        false,
        Err(CommandFailure::VenueRejected("instruction reason".to_string()))
    )]
    fn test_classify_instruction_report(
        #[case] status: InstructionReportStatus,
        #[case] error_code: Option<InstructionReportErrorCode>,
        #[case] bet_taken_is_success: bool,
        #[case] expected: Result<(), CommandFailure>,
    ) {
        assert_eq!(
            classify_instruction_report(status, error_code, bet_taken_is_success, || {
                "instruction reason".to_string()
            }),
            expected,
        );
    }

    #[rstest]
    #[case(
        Some((InstructionReportStatus::Success, None)),
        Some((InstructionReportStatus::Success, None)),
        Ok(())
    )]
    #[case(
        None,
        Some((InstructionReportStatus::Success, None)),
        Err(CommandFailure::Ambiguous("replace reason".to_string()))
    )]
    #[case(
        Some((InstructionReportStatus::Success, None)),
        None,
        Err(CommandFailure::Ambiguous("replace reason".to_string()))
    )]
    #[case(
        Some((InstructionReportStatus::Success, None)),
        Some((InstructionReportStatus::Timeout, None)),
        Err(CommandFailure::Ambiguous("replace reason".to_string()))
    )]
    #[case(
        Some((
            InstructionReportStatus::Failure,
            Some(InstructionReportErrorCode::ErrorInOrder),
        )),
        Some((InstructionReportStatus::Success, None)),
        Err(CommandFailure::VenueRejected("replace reason".to_string()))
    )]
    fn test_classify_replace_instruction(
        #[case] cancel: Option<(InstructionReportStatus, Option<InstructionReportErrorCode>)>,
        #[case] place: Option<(InstructionReportStatus, Option<InstructionReportErrorCode>)>,
        #[case] expected: Result<(), CommandFailure>,
    ) {
        let report = ReplaceInstructionReport {
            status: InstructionReportStatus::Success,
            error_code: None,
            error_message: None,
            cancel_instruction_report: cancel.map(|(status, error_code)| CancelInstructionReport {
                status,
                error_code,
                error_message: None,
                instruction: None,
                size_cancelled: None,
                cancelled_date: None,
            }),
            place_instruction_report: place.map(|(status, error_code)| PlaceInstructionReport {
                status,
                error_code,
                error_message: None,
                order_status: None,
                instruction: None,
                bet_id: None,
                placed_date: None,
                average_price_matched: None,
                size_matched: None,
            }),
        };

        assert_eq!(
            classify_replace_instruction(&report, "replace reason".to_string()),
            expected,
        );
    }

    #[rstest]
    #[case(
        Some(InstructionReportErrorCode::CancelledNotPlaced),
        Some(InstructionReportStatus::Success),
        Some(InstructionReportStatus::Failure),
        true
    )]
    #[case(
        Some(InstructionReportErrorCode::ErrorInOrder),
        Some(InstructionReportStatus::Success),
        Some(InstructionReportStatus::Failure),
        false
    )]
    #[case(
        Some(InstructionReportErrorCode::CancelledNotPlaced),
        Some(InstructionReportStatus::Failure),
        Some(InstructionReportStatus::Failure),
        false
    )]
    #[case(
        Some(InstructionReportErrorCode::CancelledNotPlaced),
        Some(InstructionReportStatus::Success),
        Some(InstructionReportStatus::Success),
        false
    )]
    #[case(
        Some(InstructionReportErrorCode::CancelledNotPlaced),
        None,
        Some(InstructionReportStatus::Failure),
        false
    )]
    #[case(
        Some(InstructionReportErrorCode::CancelledNotPlaced),
        Some(InstructionReportStatus::Success),
        None,
        false
    )]
    fn test_replace_cancelled_without_replacement(
        #[case] error_code: Option<InstructionReportErrorCode>,
        #[case] cancel_status: Option<InstructionReportStatus>,
        #[case] place_status: Option<InstructionReportStatus>,
        #[case] expected: bool,
    ) {
        let report = ReplaceInstructionReport {
            status: InstructionReportStatus::Failure,
            error_code,
            error_message: None,
            cancel_instruction_report: cancel_status.map(|status| CancelInstructionReport {
                status,
                error_code: None,
                error_message: None,
                instruction: None,
                size_cancelled: None,
                cancelled_date: None,
            }),
            place_instruction_report: place_status.map(|status| PlaceInstructionReport {
                status,
                error_code: Some(InstructionReportErrorCode::InvalidOdds),
                error_message: None,
                order_status: None,
                instruction: None,
                bet_id: None,
                placed_date: None,
                average_price_matched: None,
                size_matched: None,
            }),
        };

        assert_eq!(
            replace_cancelled_without_replacement(Some(&report)),
            expected
        );
        assert!(!replace_cancelled_without_replacement(None));
    }

    #[rstest]
    #[case(
        BetfairHttpError::MissingCredentials,
        CommandFailure::NotSent("Missing API credentials".to_string())
    )]
    #[case(
        BetfairHttpError::Timeout("request timed out".to_string()),
        CommandFailure::Ambiguous("Timeout: request timed out".to_string())
    )]
    #[case(
        BetfairHttpError::OrderRequestAmbiguous("earlier attempt".to_string()),
        CommandFailure::Ambiguous("Ambiguous order request: earlier attempt".to_string())
    )]
    #[case(
        BetfairHttpError::JsonError("request encoding".to_string()),
        CommandFailure::NotSent("JSON error: request encoding".to_string())
    )]
    #[case(
        BetfairHttpError::ResponseError("truncated response".to_string()),
        CommandFailure::Ambiguous("Response error: truncated response".to_string())
    )]
    #[case(
        BetfairHttpError::UnexpectedStatus {
            status: 500,
            body: "server error".to_string(),
        },
        CommandFailure::Ambiguous("Unexpected status 500: server error".to_string())
    )]
    #[case(
        BetfairHttpError::UnexpectedStatus {
            status: 429,
            body: "too many requests".to_string(),
        },
        CommandFailure::VenueRejected(
            "Unexpected status 429: too many requests".to_string()
        )
    )]
    #[case(
        BetfairHttpError::BetfairError {
            code: -32099,
            message: "ANGX-0001".to_string(),
            api_error_code: Some("TOO_MUCH_DATA".to_string()),
            api_error_details: Some(
                "MaxResults must be less than or equal to 1000".to_string()
            ),
        },
        CommandFailure::VenueRejected(
            "Betfair error -32099: ANGX-0001 (TOO_MUCH_DATA: MaxResults must be less than or equal to 1000)".to_string()
        )
    )]
    fn test_classify_http_error(#[case] error: BetfairHttpError, #[case] expected: CommandFailure) {
        assert_eq!(classify_http_error(&error), expected);
    }

    #[rstest]
    #[case(
        Some(InstructionReportErrorCode::ErrorInOrder),
        None,
        "unknown",
        "ErrorInOrder"
    )]
    #[case(None, Some("report error".to_string()), "unknown", "report error")]
    #[case(None, None, "unknown error", "unknown error")]
    fn test_format_betfair_reason(
        #[case] error_code: Option<InstructionReportErrorCode>,
        #[case] fallback: Option<String>,
        #[case] unknown: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(
            format_betfair_reason(error_code, fallback, unknown),
            expected
        );
    }

    #[rstest]
    fn test_ocm_state_register_and_resolve() {
        let mut state = OcmState::default();
        let client_oid = ClientOrderId::from("O-20240101-001");

        state.register_order_ref(client_oid).unwrap();

        let rfo = make_customer_order_ref(client_oid.as_str());
        let resolved = state.resolve_client_order_id(Some(&rfo));
        assert_eq!(resolved, Some(client_oid));
    }

    #[rstest]
    fn test_ocm_state_resolve_none_for_unknown_rfo() {
        let state = OcmState::default();
        assert!(state.resolve_client_order_id(Some("unknown")).is_none());
        assert!(state.resolve_client_order_id(None).is_none());
    }

    #[rstest]
    fn test_ocm_state_restore_registers_suffix_only() {
        let mut state = OcmState::default();
        let id = "O-20240101-550e8400-e29b-41d4-a716-446655440000";
        let client_oid = ClientOrderId::from(id);

        state.restore_order(
            client_oid,
            StrategyId::from("S-001"),
            VenueOrderId::from("bet-1"),
        );

        let rfo_current = make_customer_order_ref(id);
        assert_eq!(
            state.resolve_client_order_id(Some(&rfo_current)),
            Some(client_oid)
        );
        assert_eq!(state.resolve_client_order_id(Some(&id[..32])), None);
    }

    #[rstest]
    fn test_ocm_state_remove_order_correlation() {
        let mut state = OcmState::default();
        let id = "O-20240101-550e8400-e29b-41d4-a716-446655440000";
        let client_oid = ClientOrderId::from(id);

        state.restore_order(
            client_oid,
            StrategyId::from("S-001"),
            VenueOrderId::from("bet-1"),
        );
        state.remove_order_correlation(&client_oid);

        let rfo_current = make_customer_order_ref(id);
        assert_eq!(state.resolve_client_order_id(Some(&rfo_current)), None);
    }

    #[rstest]
    fn test_http_accept_emits_when_unclaimed() {
        let state = Arc::new(Mutex::new(OcmState::default()));
        let client_oid = ClientOrderId::from("O-001");
        state
            .lock()
            .register_submission(client_oid, StrategyId::from("S-001"))
            .unwrap();

        let mut emitted = false;
        emit_http_accept_if_claimed(&state, &client_oid, VenueOrderId::from("bet-1"), || {
            emitted = true;
        });
        assert!(emitted, "first HTTP accept must emit");

        // A second claim for the same order is suppressed (already accepted).
        let mut emitted_again = false;
        emit_http_accept_if_claimed(&state, &client_oid, VenueOrderId::from("bet-1"), || {
            emitted_again = true;
        });
        assert!(!emitted_again, "already-accepted order must not re-emit");
    }

    #[rstest]
    fn test_http_accept_suppressed_after_stream_report() {
        let client_oid = ClientOrderId::from("O-001");
        let mut inner = OcmState::default();
        inner
            .register_submission(client_oid, StrategyId::from("S-001"))
            .unwrap();
        inner.mark_accepted(client_oid);
        let state = Arc::new(Mutex::new(inner));

        let mut emitted = false;
        emit_http_accept_if_claimed(&state, &client_oid, VenueOrderId::from("bet-1"), || {
            emitted = true;
        });
        assert!(!emitted, "OCM-reported order must suppress the HTTP accept");
    }

    #[rstest]
    fn test_http_reject_emits_and_removes_correlation_without_stream_report() {
        let state = Arc::new(Mutex::new(OcmState::default()));
        let client_oid = ClientOrderId::from("O-001");
        state
            .lock()
            .register_submission(client_oid, StrategyId::from("S-001"))
            .unwrap();
        let mut emitted = false;

        emit_http_reject_if_unreported(
            &state,
            &client_oid,
            "BetLapsedPriceImprovementTooLarge",
            || emitted = true,
        );

        assert!(emitted);
        let rfo = make_customer_order_ref(client_oid.as_str());
        assert_eq!(state.lock().resolve_client_order_id(Some(&rfo)), None);
    }

    #[rstest]
    fn test_http_reject_suppressed_after_stream_report() {
        // OCM-first race: the stream has already moved the order through
        // a terminal state (e.g. lapsed). A late HTTP rejection would
        // hit InvalidStateTrigger and pollute the own book audit log.
        let client_oid = ClientOrderId::from("O-001");
        let mut inner = OcmState::default();
        inner
            .register_submission(client_oid, StrategyId::from("S-001"))
            .unwrap();
        inner.mark_accepted(client_oid);
        let state = Arc::new(Mutex::new(inner));
        let mut emitted = false;

        emit_http_reject_if_unreported(
            &state,
            &client_oid,
            "BetLapsedPriceImprovementTooLarge",
            || emitted = true,
        );

        assert!(!emitted);
        let rfo = make_customer_order_ref(client_oid.as_str());
        assert_eq!(
            state.lock().resolve_client_order_id(Some(&rfo)),
            Some(client_oid),
        );
    }

    fn cancel_unmatched_order(
        bet_id: &str,
        rfo: Option<String>,
    ) -> crate::stream::messages::UnmatchedOrder {
        crate::stream::messages::UnmatchedOrder {
            id: bet_id.to_string(),
            p: Decimal::new(30, 1),
            s: Decimal::new(20, 0),
            side: crate::common::enums::StreamingSide::Back,
            status: crate::common::enums::StreamingOrderStatus::ExecutionComplete,
            pt: Some(crate::common::enums::StreamingPersistenceType::Lapse),
            ot: crate::common::enums::StreamingOrderType::Limit,
            pd: 1_617_863_365_000,
            bsp: None,
            rfo,
            rfs: None,
            rc: None,
            rac: None,
            md: None,
            cd: None,
            ld: None,
            avp: None,
            sm: None,
            sr: None,
            sl: None,
            sc: Some(Decimal::new(20, 0)),
            sv: None,
            lsrc: Some(crate::common::enums::LapseStatusReasonCode::SpInPlay),
        }
    }

    fn resting_sp_unmatched_order(
        bet_id: &str,
        rfo: Option<String>,
    ) -> crate::stream::messages::UnmatchedOrder {
        crate::stream::messages::UnmatchedOrder {
            id: bet_id.to_string(),
            p: Decimal::new(10000, 1),
            s: Decimal::ZERO,
            side: crate::common::enums::StreamingSide::Back,
            status: crate::common::enums::StreamingOrderStatus::ExecutionComplete,
            pt: Some(crate::common::enums::StreamingPersistenceType::MarketOnClose),
            ot: crate::common::enums::StreamingOrderType::MarketOnClose,
            pd: 1_789_423_573_000,
            bsp: Some(Decimal::new(2, 0)),
            rfo,
            rfs: None,
            rc: None,
            rac: None,
            md: None,
            cd: None,
            ld: None,
            avp: None,
            sm: Some(Decimal::ZERO),
            sr: Some(Decimal::ZERO),
            sl: Some(Decimal::ZERO),
            sc: Some(Decimal::ZERO),
            sv: Some(Decimal::ZERO),
            lsrc: None,
        }
    }

    #[rstest]
    fn test_stream_active_quantity_includes_voided() {
        let order = crate::stream::messages::UnmatchedOrder {
            sm: Some(Decimal::from(3)),
            sr: Some(Decimal::from(4)),
            sv: Some(Decimal::from(2)),
            ..resting_sp_unmatched_order("bet-1", None)
        };

        assert_eq!(
            stream_active_quantity(&order),
            Some(Quantity::from(9)),
            "sm(3) + sr(4) + sv(2) must all contribute to the gross active quantity"
        );
    }

    #[rstest]
    fn test_current_order_active_quantity_includes_voided() {
        let mut order = make_summary(
            "bet-1",
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-08-25T00:00:00Z",
        );
        order.size_matched = Some(Decimal::from(3));
        order.size_remaining = Some(Decimal::from(4));
        order.size_voided = Some(Decimal::from(2));

        assert_eq!(
            current_order_active_quantity(&order).unwrap(),
            Quantity::from(9),
            "size_matched(3) + size_remaining(4) + size_voided(2) must all contribute, matching \
             the HTTP status-report path's gross lifecycle quantity"
        );
    }

    #[rstest]
    fn test_http_stream_and_reconciliation_agree_on_gross_active_quantity() {
        let matched = Decimal::from(3);
        let remaining = Decimal::from(4);
        let voided = Decimal::from(2);
        let expected = Quantity::from(9);

        let stream_order = crate::stream::messages::UnmatchedOrder {
            sm: Some(matched),
            sr: Some(remaining),
            sv: Some(voided),
            ..resting_sp_unmatched_order("bet-1", None)
        };
        assert_eq!(stream_active_quantity(&stream_order), Some(expected));

        let mut reconciliation_order = make_summary(
            "bet-1",
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-08-25T00:00:00Z",
        );
        reconciliation_order.size_matched = Some(matched);
        reconciliation_order.size_remaining = Some(remaining);
        reconciliation_order.size_voided = Some(voided);
        assert_eq!(
            current_order_active_quantity(&reconciliation_order).unwrap(),
            expected
        );

        let mut http_order = reconciliation_order;
        http_order.price_size.size = Decimal::ZERO;
        http_order.size_cancelled = Some(Decimal::ZERO);
        http_order.size_lapsed = Some(Decimal::ZERO);
        let report = parse_current_order_report(
            &http_order,
            AccountId::from("BETFAIR-001"),
            UnixNanos::default(),
        )
        .unwrap();
        assert_eq!(report.quantity, expected);
    }

    #[rstest]
    #[case::reduction_confirms_then_void_arrives(false)]
    #[case::void_present_before_reduction_confirms(true)]
    fn test_same_bet_reduction_and_void_ordering_agree(#[case] void_first: bool) {
        let client_order_id = ClientOrderId::from("O-1");
        let strategy_id = StrategyId::from("S-001");
        let bet_id = "bet-1";
        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(bet_id));
        state.register_pending_reduction(
            client_order_id,
            bet_id.to_string(),
            Quantity::from(10),
            Quantity::from(6),
        );

        let update = |sm: i64, sr: i64, sv: i64| crate::stream::messages::UnmatchedOrder {
            sm: Some(Decimal::from(sm)),
            sr: Some(Decimal::from(sr)),
            sv: Some(Decimal::from(sv)),
            ..resting_sp_unmatched_order(bet_id, None)
        };

        if void_first {
            // The void lands before the reduction takes visible effect on the wire: gross
            // still equals the original size, so nothing confirms yet.
            let result = BetfairExecutionClient::resolve_pending_reduction_from_stream(
                &mut state,
                Some((client_order_id, strategy_id)),
                &update(2, 7, 1),
            );
            assert_eq!(result, None);

            // The reduction now takes effect, with the earlier void still present
            let result = BetfairExecutionClient::resolve_pending_reduction_from_stream(
                &mut state,
                Some((client_order_id, strategy_id)),
                &update(2, 3, 1),
            );
            assert_eq!(
                result,
                Some((client_order_id, strategy_id, Quantity::from(6)))
            );
        } else {
            // The reduction confirms first, with no void yet
            let result = BetfairExecutionClient::resolve_pending_reduction_from_stream(
                &mut state,
                Some((client_order_id, strategy_id)),
                &update(2, 4, 0),
            );
            assert_eq!(
                result,
                Some((client_order_id, strategy_id, Quantity::from(6)))
            );

            // A later void on the same, already-confirmed bet reshuffles sr -> sv without
            // changing the gross total; it must not re-trigger or corrupt the confirmation.
            let result = BetfairExecutionClient::resolve_pending_reduction_from_stream(
                &mut state,
                Some((client_order_id, strategy_id)),
                &update(2, 3, 1),
            );
            assert_eq!(result, None);
        }

        assert_eq!(state.reduced_quantity(bet_id), Some(Quantity::from(6)));
    }

    fn emitter_with_receiver(
        account_id: AccountId,
    ) -> (
        ExecutionEventEmitter,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let clock = get_atomic_clock_realtime();
        let mut emitter = ExecutionEventEmitter::new(
            clock,
            TraderId::from("TESTER-001"),
            account_id,
            AccountType::Betting,
            None,
        );
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        emitter.set_sender(tx);
        (emitter, rx)
    }

    #[expect(
        clippy::type_complexity,
        reason = "The tuple exposes each test channel and the replay buffer"
    )]
    fn ocm_handler_at(
        ts_init: UnixNanos,
        pending_resync: bool,
    ) -> (
        StreamMessageHandler,
        tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        Arc<Mutex<Vec<ReceivedOcm>>>,
    ) {
        let account_id = AccountId::from("BETFAIR-001");
        let (emitter, execution_rx) = emitter_with_receiver(account_id);
        let (data_tx, data_rx) = tokio::sync::mpsc::unbounded_channel();
        let (reconnect_tx, _reconnect_rx) = tokio::sync::mpsc::unbounded_channel();
        let (account_refresh_tx, _account_refresh_rx) = tokio::sync::mpsc::unbounded_channel();
        let replay_buffer = Arc::new(Mutex::new(Vec::new()));
        let clock = Box::leak(Box::new(AtomicTime::new(false, ts_init)));

        let handler = BetfairExecutionClient::create_ocm_handler(
            emitter,
            account_id,
            Currency::GBP(),
            Arc::new(Mutex::new(OcmState::default())),
            data_tx.into(),
            None,
            false,
            reconnect_tx,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(pending_resync)),
            Arc::new(ReconciliationGate::default()),
            Arc::clone(&replay_buffer),
            account_refresh_tx,
            clock,
        );

        (handler, data_rx, execution_rx, replay_buffer)
    }

    #[rstest]
    fn test_ocm_handler_sets_init_from_clock() {
        let ts_init = UnixNanos::from(1_800_000_000_000_000_004);

        let (handler, mut data_rx, _execution_rx, replay_buffer) = ocm_handler_at(ts_init, false);
        let data = load_test_json("stream/ocm_VOIDED.json");

        handler(stream_decode(data.as_bytes()).unwrap());

        let custom = std::iter::from_fn(|| data_rx.try_recv().ok())
            .find_map(|event| match event {
                DataEvent::Data(Data::Custom(custom))
                    if custom.data.as_any().is::<BetfairOrderVoided>() =>
                {
                    Some(custom.data)
                }
                _ => None,
            })
            .expect("expected BetfairOrderVoided custom data");
        let voided = custom
            .as_any()
            .downcast_ref::<BetfairOrderVoided>()
            .unwrap();

        assert_eq!(voided.ts_event, UnixNanos::from(1_617_863_371_576_000_000));
        assert_eq!(voided.ts_init, ts_init);
        assert!(replay_buffer.lock().is_empty());
    }

    #[rstest]
    fn test_ocm_handler_preserves_buffered_init() {
        let ts_init = UnixNanos::from(1_800_000_000_000_000_005);

        let (handler, mut data_rx, mut execution_rx, replay_buffer) = ocm_handler_at(ts_init, true);
        let data = load_test_json("stream/ocm_VOIDED.json");

        handler(stream_decode(data.as_bytes()).unwrap());

        let received = replay_buffer.lock().pop().unwrap();

        assert!(data_rx.try_recv().is_err());
        assert!(execution_rx.try_recv().is_err());

        let account_id = AccountId::from("BETFAIR-001");
        let (emitter, _execution_rx) = emitter_with_receiver(account_id);
        let (data_tx, mut data_rx) = tokio::sync::mpsc::unbounded_channel();
        BetfairExecutionClient::process_ocm(
            &received,
            account_id,
            Currency::GBP(),
            &emitter,
            &Arc::new(Mutex::new(OcmState::default())),
            &data_tx.into(),
            None,
            false,
            None,
        );

        let custom = std::iter::from_fn(|| data_rx.try_recv().ok())
            .find_map(|event| match event {
                DataEvent::Data(Data::Custom(custom))
                    if custom.data.as_any().is::<BetfairOrderVoided>() =>
                {
                    Some(custom.data)
                }
                _ => None,
            })
            .expect("expected buffered BetfairOrderVoided custom data");
        let voided = custom
            .as_any()
            .downcast_ref::<BetfairOrderVoided>()
            .unwrap();

        assert_eq!(voided.ts_event, UnixNanos::from(1_617_863_371_576_000_000));
        assert_eq!(voided.ts_init, ts_init);
        assert!(replay_buffer.lock().is_empty());
    }

    #[rstest]
    fn test_ocm_handler_buffers_each_segment_once() {
        let ts_init = UnixNanos::from(1_800_000_000_000_000_006);
        let (handler, mut data_rx, mut execution_rx, replay_buffer) = ocm_handler_at(ts_init, true);
        let data = load_test_json("stream/ocm_SEGMENTS.jsonl");

        for line in data.lines() {
            handler(stream_decode(line.as_bytes()).unwrap());
        }

        let received = replay_buffer.lock();
        assert_eq!(received.len(), 3);
        assert_eq!(
            received[0].message.segment_type,
            Some(SegmentType::SegStart)
        );
        assert_eq!(received[1].message.segment_type, Some(SegmentType::Seg));
        assert_eq!(received[2].message.segment_type, Some(SegmentType::SegEnd));
        assert!(received.iter().all(|message| message.ts_init == ts_init));
        assert_eq!(
            received
                .iter()
                .map(|message| message.message.oc.as_ref().unwrap()[0].id.as_str())
                .collect::<Vec<_>>(),
            vec!["1.100001", "1.100002", "1.100003"],
        );
        assert!(data_rx.try_recv().is_err());
        assert!(execution_rx.try_recv().is_err());
    }

    #[rstest]
    fn test_ocm_handler_stress_buffers_segments_once_in_order() {
        const SEQUENCE_COUNT: usize = 1_024;
        const MAX_MIDDLE_SEGMENTS: usize = 15;

        let ts_init = UnixNanos::from(1_800_000_000_000_000_007);
        let (handler, mut data_rx, mut execution_rx, replay_buffer) = ocm_handler_at(ts_init, true);
        let data = load_test_json("stream/ocm_SEGMENTS.jsonl");
        let segments = data.lines().collect::<Vec<_>>();
        let mut expected = Vec::new();

        for sequence in 0..SEQUENCE_COUNT {
            handler(stream_decode(segments[0].as_bytes()).unwrap());
            expected.push((SegmentType::SegStart, "1.100001"));

            for _ in 0..sequence % (MAX_MIDDLE_SEGMENTS + 1) {
                handler(stream_decode(segments[1].as_bytes()).unwrap());
                expected.push((SegmentType::Seg, "1.100002"));
            }

            handler(stream_decode(segments[2].as_bytes()).unwrap());
            expected.push((SegmentType::SegEnd, "1.100003"));
        }

        let received = replay_buffer.lock();
        assert_eq!(received.len(), expected.len());
        for (message, (segment_type, market_id)) in received.iter().zip(expected) {
            assert_eq!(message.message.segment_type, Some(segment_type));
            assert_eq!(message.ts_init, ts_init);
            assert_eq!(
                message.message.oc.as_ref().unwrap()[0].id.as_str(),
                market_id,
            );
        }
        assert!(data_rx.try_recv().is_err());
        assert!(execution_rx.try_recv().is_err());
    }

    #[rstest]
    fn test_tracked_cancel_emits_direct_order_canceled() {
        // A tracked cancel must emit a direct OrderCanceled, not a deferrable report.
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-CANCEL-001");
        let strategy_id = StrategyId::from("S-QUOTER");

        let mut inner = OcmState::default();
        inner
            .register_submission(client_order_id, strategy_id)
            .unwrap();
        inner.mark_accepted(client_order_id); // accepted before cancel (no synthesized accept)
        let ocm_state = Arc::new(Mutex::new(inner));

        let (emitter, mut rx) = emitter_with_receiver(account_id);
        let rfo = make_customer_order_ref(client_order_id.as_str());
        let uo = cancel_unmatched_order("bet_cancel", Some(rfo));

        let processed = BetfairExecutionClient::process_unmatched_order(
            &uo,
            InstrumentId::from("1.234567-12345-0.0.BETFAIR"),
            account_id,
            Currency::from("GBP"),
            &emitter,
            &ocm_state,
            UnixNanos::default(),
            UnixNanos::default(),
        );

        assert!(processed);

        match rx.try_recv().expect("expected an execution event") {
            ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) => {
                assert_eq!(canceled.client_order_id, client_order_id);
                assert_eq!(canceled.strategy_id, strategy_id);
                assert_eq!(
                    canceled.venue_order_id,
                    Some(VenueOrderId::from("bet_cancel"))
                );
            }
            other => panic!("expected a direct OrderCanceled event, was {other:?}"),
        }

        assert!(
            rx.try_recv().is_err(),
            "tracked cancel must not also emit a status report",
        );
    }

    #[rstest]
    fn test_untracked_cancel_emits_status_report() {
        // An order with no registered identity is external: its cancel takes the report path.
        let account_id = AccountId::from("BETFAIR-001");
        let ocm_state = Arc::new(Mutex::new(OcmState::default()));

        let (emitter, mut rx) = emitter_with_receiver(account_id);
        let uo = cancel_unmatched_order("bet_external", Some("EXTERNAL-REF".to_string()));

        let processed = BetfairExecutionClient::process_unmatched_order(
            &uo,
            InstrumentId::from("1.234567-12345-0.0.BETFAIR"),
            account_id,
            Currency::from("GBP"),
            &emitter,
            &ocm_state,
            UnixNanos::default(),
            UnixNanos::default(),
        );

        assert!(processed);

        match rx.try_recv().expect("expected an execution event") {
            ExecutionEvent::Report(ExecutionReport::Order(report)) => {
                assert_eq!(report.order_status, OrderStatus::Canceled);
                assert_eq!(report.venue_order_id, VenueOrderId::from("bet_external"));
            }
            other => panic!("expected an OrderStatusReport, was {other:?}"),
        }
    }

    #[rstest]
    fn test_tracked_resting_sp_bet_stays_open() {
        // A resting SP bet is execution-complete with zero sizes but cannot be
        // cancelled: it must not emit a terminal event or be marked terminal.
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-SP-001");
        let strategy_id = StrategyId::from("S-QUOTER");

        let mut inner = OcmState::default();
        inner
            .register_submission(client_order_id, strategy_id)
            .unwrap();
        inner.mark_accepted(client_order_id);
        let ocm_state = Arc::new(Mutex::new(inner));

        let (emitter, mut rx) = emitter_with_receiver(account_id);
        let rfo = make_customer_order_ref(client_order_id.as_str());
        let uo = resting_sp_unmatched_order("bet_sp_resting", Some(rfo));

        let processed = BetfairExecutionClient::process_unmatched_order(
            &uo,
            InstrumentId::from("1.234567-12345-0.0.BETFAIR"),
            account_id,
            Currency::from("GBP"),
            &emitter,
            &ocm_state,
            UnixNanos::default(),
            UnixNanos::default(),
        );

        assert!(processed);
        assert!(
            rx.try_recv().is_err(),
            "resting SP bet must not emit a terminal event",
        );

        // The bet was not marked terminal, so a repeat update still processes
        let processed_again = BetfairExecutionClient::process_unmatched_order(
            &uo,
            InstrumentId::from("1.234567-12345-0.0.BETFAIR"),
            account_id,
            Currency::from("GBP"),
            &emitter,
            &ocm_state,
            UnixNanos::default(),
            UnixNanos::default(),
        );

        assert!(processed_again);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_ambiguous_customer_order_ref_does_not_route_status_or_fill() {
        let account_id = AccountId::from("BETFAIR-001");
        let customer_order_ref = "12345678901234567890123456789012";
        let first = ClientOrderId::from(format!("FIRST-{customer_order_ref}"));
        let second = ClientOrderId::from(format!("SECOND-{customer_order_ref}"));
        let mut state = OcmState::default();
        state.restore_order(
            first,
            StrategyId::from("S-FIRST"),
            VenueOrderId::from("bet-first"),
        );
        state.restore_order(
            second,
            StrategyId::from("S-SECOND"),
            VenueOrderId::from("bet-second"),
        );
        let ocm_state = Arc::new(Mutex::new(state));
        let (emitter, mut rx) = emitter_with_receiver(account_id);
        let order = fill_unmatched_order(
            "bet-ambiguous",
            Some(customer_order_ref.to_string()),
            Decimal::new(10, 0),
        );

        let processed = BetfairExecutionClient::process_unmatched_order(
            &order,
            InstrumentId::from("1.234567-12345-0.0.BETFAIR"),
            account_id,
            Currency::from("GBP"),
            &emitter,
            &ocm_state,
            UnixNanos::default(),
            UnixNanos::default(),
        );

        assert!(processed);

        let event = rx.try_recv().unwrap();

        let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) = event else {
            panic!("expected order and fill reports together, was {event:?}");
        };

        let [fill] = fills.as_slice() else {
            panic!("expected one fill, was {fills:?}");
        };

        let venue_order_id = VenueOrderId::from("bet-ambiguous");
        assert_eq!(report.client_order_id, None);
        assert_eq!(report.venue_order_id, venue_order_id);
        assert_eq!(fill.client_order_id, None);
        assert_eq!(fill.venue_order_id, venue_order_id);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_ambiguous_customer_order_ref_does_not_evict_known_pending_identity() {
        let account_id = AccountId::from("BETFAIR-001");
        let suffix = "12345678901234567890123456789012";
        let first = ClientOrderId::from(format!("FIRST-{suffix}"));
        let second = ClientOrderId::from(format!("SECOND-{suffix}"));
        let bet_id = "bet-first";
        let mut state = OcmState::default();
        state.restore_order(
            first,
            StrategyId::from("S-FIRST"),
            VenueOrderId::from(bet_id),
        );
        state.restore_order(
            second,
            StrategyId::from("S-SECOND"),
            VenueOrderId::from("bet-second"),
        );
        state.register_pending_replace(first, bet_id.to_string(), Some(Quantity::from(20)));
        state.mark_pending_replace_ambiguous(first, bet_id);
        state.fill_tracker.advance_cumulative_fill(
            bet_id,
            Decimal::from(2),
            Some(Decimal::from(3)),
            Decimal::from(3),
        );
        let ocm_state = Arc::new(Mutex::new(state));
        let (emitter, mut rx) = emitter_with_receiver(account_id);
        let order = cancel_unmatched_order(bet_id, Some(suffix.to_string()));

        let processed = BetfairExecutionClient::process_unmatched_order(
            &order,
            InstrumentId::from("1.234567-12345-0.0.BETFAIR"),
            account_id,
            Currency::GBP(),
            &emitter,
            &ocm_state,
            UnixNanos::from(1),
            UnixNanos::from(1),
        );
        let report = match rx.try_recv().unwrap() {
            ExecutionEvent::Report(ExecutionReport::Order(report)) => *report,
            other => panic!("expected fail-closed order report, was {other:?}"),
        };

        let mut state = ocm_state.lock();
        for index in 0..=OcmState::DEDUP_RETENTION {
            state.mark_terminal_order(format!("external-bet-{index}"));
        }
        let replay = state.fill_tracker.advance_cumulative_fill(
            bet_id,
            Decimal::from(2),
            Some(Decimal::from(3)),
            Decimal::from(3),
        );
        let mut reports = vec![report];
        let updates = resolve_pending_modifies_in_state(
            &mut reports,
            &AHashMap::new(),
            &AHashMap::new(),
            &mut state,
            &emitter,
            None,
        );

        assert!(processed);
        assert!(updates.is_empty());
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].client_order_id, None);
        assert_eq!(reports[0].venue_order_id, VenueOrderId::from(bet_id));
        assert_eq!(
            state.order_strategy_id(&first),
            Some(StrategyId::from("S-FIRST"))
        );
        assert!(state.should_suppress_cancel(&first, bet_id));
        assert!(state.pending_replace_awaits_reconciliation(&first, bet_id));
        assert!(!state.is_retained_terminal_order(&first));
        assert!(state.terminal_orders.contains(bet_id));
        assert!(replay.is_none());
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_ambiguous_customer_order_ref_bounds_known_current_terminal_identity() {
        let account_id = AccountId::from("BETFAIR-001");
        let suffix = "12345678901234567890123456789012";
        let first = ClientOrderId::from(format!("FIRST-{suffix}"));
        let second = ClientOrderId::from(format!("SECOND-{suffix}"));
        let bet_id = "bet-first";
        let mut state = OcmState::default();
        state.restore_order(
            first,
            StrategyId::from("S-FIRST"),
            VenueOrderId::from(bet_id),
        );
        state.restore_order(
            second,
            StrategyId::from("S-SECOND"),
            VenueOrderId::from("bet-second"),
        );
        let ocm_state = Arc::new(Mutex::new(state));
        let (emitter, mut rx) = emitter_with_receiver(account_id);
        let order = cancel_unmatched_order(bet_id, Some(suffix.to_string()));

        let processed = BetfairExecutionClient::process_unmatched_order(
            &order,
            InstrumentId::from("1.234567-12345-0.0.BETFAIR"),
            account_id,
            Currency::GBP(),
            &emitter,
            &ocm_state,
            UnixNanos::from(1),
            UnixNanos::from(1),
        );
        let report = match rx.try_recv().unwrap() {
            ExecutionEvent::Report(ExecutionReport::Order(report)) => report,
            other => panic!("expected fail-closed order report, was {other:?}"),
        };

        let mut state = ocm_state.lock();
        assert!(state.is_retained_terminal_order(&first));
        for index in 0..OcmState::DEDUP_RETENTION {
            state.mark_terminal_order(format!("external-bet-{index}"));
        }

        assert!(processed);
        assert_eq!(report.client_order_id, None);
        assert_eq!(report.venue_order_id, VenueOrderId::from(bet_id));
        assert_eq!(state.order_strategy_id(&first), None);
        assert!(!state.terminal_orders.contains(bet_id));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_untracked_order_with_fill_reports_with_resolved_id() {
        // Resolved rfo but untracked: the fill is reported with the resolved
        // client_order_id patched on.
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-EXT-FILL");

        let mut inner = OcmState::default();
        inner.register_order_ref(client_order_id).unwrap();
        let ocm_state = Arc::new(Mutex::new(inner));

        let (emitter, mut rx) = emitter_with_receiver(account_id);
        let rfo = make_customer_order_ref(client_order_id.as_str());
        let uo = fill_unmatched_order("bet_ext_fill", Some(rfo), Decimal::new(10, 0));

        let processed = BetfairExecutionClient::process_unmatched_order(
            &uo,
            InstrumentId::from("1.234567-12345-0.0.BETFAIR"),
            account_id,
            Currency::from("GBP"),
            &emitter,
            &ocm_state,
            UnixNanos::default(),
            UnixNanos::default(),
        );

        assert!(processed);

        let event = rx.try_recv().unwrap();

        let ExecutionEvent::Report(ExecutionReport::OrderWithFills(report, fills)) = event else {
            panic!("expected order and fill reports together, was {event:?}");
        };

        let [fill] = fills.as_slice() else {
            panic!("expected one fill, was {fills:?}");
        };

        let venue_order_id = VenueOrderId::from("bet_ext_fill");
        assert_eq!(report.client_order_id, Some(client_order_id));
        assert_eq!(report.venue_order_id, venue_order_id);
        assert_eq!(fill.client_order_id, Some(client_order_id));
        assert_eq!(fill.venue_order_id, venue_order_id);
        assert_eq!(fill.last_qty.as_decimal(), Decimal::new(10, 0));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_unparsable_order_returns_false_without_emitting() {
        let account_id = AccountId::from("BETFAIR-001");
        let ocm_state = Arc::new(Mutex::new(OcmState::default()));
        let (emitter, mut rx) = emitter_with_receiver(account_id);

        let mut uo = cancel_unmatched_order("bet_bad", None);
        uo.pt = None; // LIMIT without persistence type -> parse error

        let processed = BetfairExecutionClient::process_unmatched_order(
            &uo,
            InstrumentId::from("1.234567-12345-0.0.BETFAIR"),
            account_id,
            Currency::from("GBP"),
            &emitter,
            &ocm_state,
            UnixNanos::default(),
            UnixNanos::default(),
        );

        assert!(!processed);
        assert!(rx.try_recv().is_err(), "unparsable order must emit nothing");
    }

    #[rstest]
    fn test_process_ocm_voided_emits_custom_data() {
        // An ExecutionComplete order with size_voided > 0 publishes a
        // BetfairOrderVoided custom data event.
        let data = crate::common::testing::load_test_json("stream/ocm_VOIDED.json");
        let ocm = match crate::stream::messages::stream_decode(data.as_bytes()).unwrap() {
            crate::stream::messages::StreamMessage::OrderChange(ocm) => ocm,
            other => panic!("expected an OCM stream message, was {other:?}"),
        };

        let account_id = AccountId::from("BETFAIR-001");
        let ocm_state = Arc::new(Mutex::new(OcmState::default()));
        let (emitter, _rx) = emitter_with_receiver(account_id);
        let (data_tx, mut data_rx) = tokio::sync::mpsc::unbounded_channel();
        let (account_refresh_tx, mut account_refresh_rx) = tokio::sync::mpsc::unbounded_channel();

        let received = ReceivedOcm {
            message: ocm,
            ts_init: UnixNanos::from(1_800_000_000_000_000_004),
        };

        BetfairExecutionClient::process_ocm(
            &received,
            account_id,
            Currency::from("GBP"),
            &emitter,
            &ocm_state,
            &data_tx.into(),
            None,
            false,
            Some(&account_refresh_tx),
        );

        let voided = std::iter::from_fn(|| data_rx.try_recv().ok())
            .any(|event| matches!(event, DataEvent::Data(Data::Custom(_))));
        assert!(voided, "voided OCM must publish a custom voided data event");
        assert!(account_refresh_rx.try_recv().is_ok());
    }

    #[rstest]
    #[case("stream/ocm_VOIDED.json", Decimal::new(50, 0), Decimal::new(50, 0))]
    #[case(
        "stream/ocm_VOIDED_partial.json",
        Decimal::new(60, 0),
        Decimal::new(40, 0)
    )]
    fn test_tracked_void_fixture_emits_terminal_fill_correction(
        #[case] fixture: &str,
        #[case] matched: Decimal,
        #[case] voided: Decimal,
    ) {
        let data = crate::common::testing::load_test_json(fixture);
        let ocm = match crate::stream::messages::stream_decode(data.as_bytes()).unwrap() {
            crate::stream::messages::StreamMessage::OrderChange(ocm) => ocm,
            other => panic!("expected an OCM stream message, was {other:?}"),
        };
        let market = &ocm.oc.as_ref().unwrap()[0];
        let runner = &market.orc.as_ref().unwrap()[0];
        let uo = &runner.uo.as_ref().unwrap()[0];
        let client_order_id = ClientOrderId::from(uo.rfo.as_deref().unwrap());
        let strategy_id = StrategyId::from("S-VOID");
        let account_id = AccountId::from("BETFAIR-001");
        let mut inner = OcmState::default();
        inner
            .register_submission(client_order_id, strategy_id)
            .unwrap();
        inner.mark_accepted(client_order_id);
        let state = Arc::new(Mutex::new(inner));
        let (emitter, mut rx) = emitter_with_receiver(account_id);

        let processed = BetfairExecutionClient::process_unmatched_order(
            uo,
            make_instrument_id(&market.id, runner.id, Decimal::ZERO),
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            parse_millis_timestamp(ocm.pt),
            parse_millis_timestamp(ocm.pt),
        );

        let filled = match rx.try_recv().unwrap() {
            ExecutionEvent::Order(OrderEventAny::Filled(event)) => event,
            other => panic!("expected OrderFilled, was {other:?}"),
        };
        let fill_voided = match rx.try_recv().unwrap() {
            ExecutionEvent::Order(OrderEventAny::FillVoided(event)) => event,
            other => panic!("expected OrderFillVoided, was {other:?}"),
        };
        assert!(processed);
        assert_eq!(filled.last_qty.as_decimal(), matched);
        assert_ne!(fill_voided.trade_id, filled.trade_id);
        assert_eq!(fill_voided.voided_qty.as_decimal(), voided);
        assert_eq!(fill_voided.commission_voided, None);
        assert!(!fill_voided.is_reopened);
        assert_eq!(fill_voided.causation_id, Some(filled.event_id));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_terminal_bet_allows_increased_cumulative_void_report() {
        let data = crate::common::testing::load_test_json("stream/ocm_VOIDED_partial.json");
        let ocm = match crate::stream::messages::stream_decode(data.as_bytes()).unwrap() {
            crate::stream::messages::StreamMessage::OrderChange(ocm) => ocm,
            other => panic!("expected an OCM stream message, was {other:?}"),
        };
        let market = &ocm.oc.as_ref().unwrap()[0];
        let runner = &market.orc.as_ref().unwrap()[0];
        let mut uo = runner.uo.as_ref().unwrap()[0].clone();
        let client_order_id = ClientOrderId::from(uo.rfo.as_deref().unwrap());
        let account_id = AccountId::from("BETFAIR-001");
        let mut inner = OcmState::default();
        inner
            .register_submission(client_order_id, StrategyId::from("S-VOID"))
            .unwrap();
        inner.mark_accepted(client_order_id);
        let state = Arc::new(Mutex::new(inner));
        let (emitter, mut rx) = emitter_with_receiver(account_id);
        let instrument_id = make_instrument_id(&market.id, runner.id, Decimal::ZERO);
        let ts = parse_millis_timestamp(ocm.pt);

        let first = BetfairExecutionClient::process_unmatched_order(
            &uo,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            ts,
            ts,
        );
        let first_events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
        uo.sm = Some(Decimal::new(50, 0));
        uo.sv = Some(Decimal::new(50, 0));
        let increased = BetfairExecutionClient::process_unmatched_order(
            &uo,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            ts,
            ts,
        );
        let fill_voided = match rx.try_recv().unwrap() {
            ExecutionEvent::Order(OrderEventAny::FillVoided(fill_voided)) => fill_voided,
            other => panic!("expected a direct fill void correction, was {other:?}"),
        };
        let duplicate = BetfairExecutionClient::process_unmatched_order(
            &uo,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            ts,
            ts,
        );

        assert!(first);
        assert_eq!(first_events.len(), 2);
        assert!(increased);
        assert_eq!(fill_voided.client_order_id, client_order_id);
        assert_eq!(fill_voided.strategy_id, StrategyId::from("S-VOID"));
        assert_eq!(
            fill_voided.venue_order_id,
            VenueOrderId::from(uo.id.as_str()),
        );
        assert_eq!(fill_voided.voided_qty, Quantity::from("10.00"));
        assert!(!duplicate);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_retained_terminal_order_routes_late_fill_and_void_by_bet_id() {
        let client_order_id = ClientOrderId::from("O-LATE-FILL");
        let strategy_id = StrategyId::from("S-001");
        let account_id = AccountId::from("BETFAIR-001");
        let bet_id = "late-fill-bet";
        let mut inner = OcmState::default();
        inner
            .register_submission(client_order_id, strategy_id)
            .unwrap();
        inner.mark_accepted(client_order_id);
        inner.bind_venue_order_id(&client_order_id, VenueOrderId::from(bet_id));
        let state = Arc::new(Mutex::new(inner));
        let (emitter, mut rx) = emitter_with_receiver(account_id);
        let instrument_id = InstrumentId::from("1.234567-12345-0.0.BETFAIR");
        let mut terminal = cancel_unmatched_order(
            bet_id,
            Some(make_customer_order_ref(client_order_id.as_str())),
        );

        let first = BetfairExecutionClient::process_unmatched_order(
            &terminal,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(1),
            UnixNanos::from(1),
        );
        let canceled = match rx.try_recv().unwrap() {
            ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) => canceled,
            other => panic!("expected initial cancel, was {other:?}"),
        };

        terminal.rfo = None;
        terminal.sm = Some(Decimal::from(2));
        terminal.sc = Some(Decimal::from(18));
        terminal.avp = Some(Decimal::from(3));
        let late = BetfairExecutionClient::process_unmatched_order(
            &terminal,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(2),
            UnixNanos::from(2),
        );
        let filled = match rx.try_recv().unwrap() {
            ExecutionEvent::Order(OrderEventAny::Filled(filled)) => filled,
            other => panic!("expected direct late fill, was {other:?}"),
        };
        let reclosed = match rx.try_recv().unwrap() {
            ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) => canceled,
            other => panic!("expected re-close after late fill, was {other:?}"),
        };
        let duplicate = BetfairExecutionClient::process_unmatched_order(
            &terminal,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(3),
            UnixNanos::from(3),
        );

        terminal.sv = Some(Decimal::from(2));
        terminal.sc = Some(Decimal::from(16));
        let corrected = BetfairExecutionClient::process_unmatched_order(
            &terminal,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(4),
            UnixNanos::from(4),
        );
        let correction_fill = match rx.try_recv().unwrap() {
            ExecutionEvent::Order(OrderEventAny::Filled(filled)) => filled,
            other => panic!("expected fill preceding correction, was {other:?}"),
        };
        let correction_reclose = match rx.try_recv().unwrap() {
            ExecutionEvent::Order(OrderEventAny::Canceled(canceled)) => canceled,
            other => panic!("expected re-close preceding correction, was {other:?}"),
        };
        let fill_voided = match rx.try_recv().unwrap() {
            ExecutionEvent::Order(OrderEventAny::FillVoided(fill_voided)) => fill_voided,
            other => panic!("expected direct fill void correction, was {other:?}"),
        };
        let correction_duplicate = BetfairExecutionClient::process_unmatched_order(
            &terminal,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(5),
            UnixNanos::from(5),
        );

        assert!(first);
        assert!(late);
        assert_eq!(canceled.client_order_id, client_order_id);
        assert_eq!(filled.client_order_id, client_order_id);
        assert_eq!(filled.strategy_id, strategy_id);
        assert_eq!(filled.venue_order_id, VenueOrderId::from(bet_id));
        assert_eq!(filled.last_qty, Quantity::from("2.00"));
        assert_eq!(reclosed.client_order_id, client_order_id);
        assert!(!duplicate);
        assert!(corrected);
        assert_eq!(correction_fill.client_order_id, client_order_id);
        assert_eq!(correction_fill.last_qty, Quantity::from("2.00"));
        assert_eq!(correction_reclose.client_order_id, client_order_id);
        assert_eq!(fill_voided.client_order_id, client_order_id);
        assert_eq!(fill_voided.strategy_id, strategy_id);
        assert_eq!(fill_voided.venue_order_id, VenueOrderId::from(bet_id));
        assert_eq!(fill_voided.voided_qty, Quantity::from("2.00"));
        assert_eq!(fill_voided.causation_id, Some(correction_fill.event_id));
        assert!(!correction_duplicate);
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_retained_terminal_price_restatement_does_not_reclose() {
        let client_order_id = ClientOrderId::from("O-RULE4-LAPSE");
        let strategy_id = StrategyId::from("S-001");
        let account_id = AccountId::from("BETFAIR-001");
        let bet_id = "rule4-lapse-bet";
        let mut inner = OcmState::default();
        inner
            .register_submission(client_order_id, strategy_id)
            .unwrap();
        inner.mark_accepted(client_order_id);
        inner.bind_venue_order_id(&client_order_id, VenueOrderId::from(bet_id));
        let state = Arc::new(Mutex::new(inner));
        let (emitter, mut rx) = emitter_with_receiver(account_id);
        let instrument_id = InstrumentId::from("1.234567-12345-0.0.BETFAIR");
        let mut terminal = cancel_unmatched_order(
            bet_id,
            Some(make_customer_order_ref(client_order_id.as_str())),
        );
        terminal.sm = Some(Decimal::from(2));
        terminal.sc = Some(Decimal::from(18));
        terminal.avp = Some(Decimal::from(12));

        assert!(BetfairExecutionClient::process_unmatched_order(
            &terminal,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(1),
            UnixNanos::from(1),
        ));
        let opened = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
        assert!(
            opened
                .iter()
                .any(|event| matches!(event, ExecutionEvent::Order(OrderEventAny::Filled(_))))
        );
        assert!(
            opened
                .iter()
                .any(|event| matches!(event, ExecutionEvent::Order(OrderEventAny::Canceled(_))))
        );

        terminal.avp = Some(Decimal::new(947, 2));
        assert!(BetfairExecutionClient::process_unmatched_order(
            &terminal,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(2),
            UnixNanos::from(2),
        ));

        let restated = match rx.try_recv().expect("price restatement") {
            ExecutionEvent::Order(OrderEventAny::Filled(filled)) => filled,
            other => panic!("expected a price restatement, was {other:?}"),
        };

        assert_eq!(restated.client_order_id, client_order_id);
        assert_eq!(restated.last_px, Price::from("9.47"));
        assert_eq!(restated.last_qty, Quantity::from("2.00"));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_retained_terminal_all_void_correction_does_not_reclose() {
        let client_order_id = ClientOrderId::from("O-ALL-VOID");
        let strategy_id = StrategyId::from("S-001");
        let account_id = AccountId::from("BETFAIR-001");
        let bet_id = "all-void-bet";
        let mut inner = OcmState::default();
        inner.restore_order(client_order_id, strategy_id, VenueOrderId::from(bet_id));
        inner.fill_tracker.advance_cumulative_fill(
            bet_id,
            Decimal::from(2),
            Some(Decimal::from(3)),
            Decimal::from(3),
        );
        inner.retain_terminal_order(client_order_id, bet_id);
        let state = Arc::new(Mutex::new(inner));
        let (emitter, mut rx) = emitter_with_receiver(account_id);
        let instrument_id = InstrumentId::from("1.234567-12345-0.0.BETFAIR");
        let mut correction = cancel_unmatched_order(bet_id, None);
        correction.sm = Some(Decimal::ZERO);
        correction.sc = None;
        correction.sv = Some(Decimal::from(4));
        correction.avp = Some(Decimal::from(3));

        let processed = BetfairExecutionClient::process_unmatched_order(
            &correction,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(1),
            UnixNanos::from(1),
        );
        let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
        let duplicate = BetfairExecutionClient::process_unmatched_order(
            &correction,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(2),
            UnixNanos::from(2),
        );

        assert!(processed);
        assert_eq!(events.len(), 3);
        assert!(matches!(
            &events[0],
            ExecutionEvent::Order(OrderEventAny::Filled(filled))
                if filled.client_order_id == client_order_id
                    && filled.last_qty == Quantity::from("2.00")
        ));
        assert!(matches!(
            &events[1],
            ExecutionEvent::Order(OrderEventAny::FillVoided(fill_voided))
                if fill_voided.client_order_id == client_order_id
                    && fill_voided.voided_qty == Quantity::from("2.00")
        ));
        assert!(matches!(
            &events[2],
            ExecutionEvent::Order(OrderEventAny::FillVoided(fill_voided))
                if fill_voided.client_order_id == client_order_id
                    && fill_voided.voided_qty == Quantity::from("2.00")
        ));
        assert!(!duplicate);
        assert!(rx.try_recv().is_err());
    }

    fn fill_unmatched_order(
        bet_id: &str,
        rfo: Option<String>,
        size_matched: Decimal,
    ) -> crate::stream::messages::UnmatchedOrder {
        crate::stream::messages::UnmatchedOrder {
            id: bet_id.to_string(),
            p: Decimal::new(20, 1),
            s: Decimal::new(20, 0),
            side: crate::common::enums::StreamingSide::Back,
            status: crate::common::enums::StreamingOrderStatus::Executable,
            pt: Some(crate::common::enums::StreamingPersistenceType::Lapse),
            ot: crate::common::enums::StreamingOrderType::Limit,
            pd: 1_617_863_365_000,
            bsp: None,
            rfo,
            rfs: None,
            rc: None,
            rac: None,
            md: None,
            cd: None,
            ld: None,
            avp: Some(Decimal::new(20, 1)),
            sm: Some(size_matched),
            sr: None,
            sl: None,
            sc: None,
            sv: None,
            lsrc: None,
        }
    }

    #[rstest]
    fn test_tracked_fill_synthesizes_accept_then_emits_filled() {
        // First OCM is a fill with no prior accept: synthesize OrderAccepted, then OrderFilled.
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-FILL-100");
        let strategy_id = StrategyId::from("S-QUOTER");

        let mut inner = OcmState::default();
        inner
            .register_submission(client_order_id, strategy_id)
            .unwrap();
        let ocm_state = Arc::new(Mutex::new(inner));

        let (emitter, mut rx) = emitter_with_receiver(account_id);
        let rfo = make_customer_order_ref(client_order_id.as_str());
        let uo = fill_unmatched_order("bet_fill", Some(rfo), Decimal::new(10, 0));

        let processed = BetfairExecutionClient::process_unmatched_order(
            &uo,
            InstrumentId::from("1.234567-12345-0.0.BETFAIR"),
            account_id,
            Currency::from("GBP"),
            &emitter,
            &ocm_state,
            UnixNanos::default(),
            UnixNanos::default(),
        );

        assert!(processed);

        match rx.try_recv().expect("expected an accepted event") {
            ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) => {
                assert_eq!(accepted.client_order_id, client_order_id);
                assert_eq!(accepted.strategy_id, strategy_id);
            }
            other => panic!("expected a synthesized OrderAccepted, was {other:?}"),
        }

        match rx.try_recv().expect("expected a filled event") {
            ExecutionEvent::Order(OrderEventAny::Filled(filled)) => {
                assert_eq!(filled.client_order_id, client_order_id);
                assert_eq!(filled.strategy_id, strategy_id);
                assert_eq!(filled.venue_order_id, VenueOrderId::from("bet_fill"));
                assert_eq!(filled.last_qty.as_decimal(), Decimal::new(10, 0));
            }
            other => panic!("expected a direct OrderFilled event, was {other:?}"),
        }

        assert!(
            rx.try_recv().is_err(),
            "tracked fill must not also emit a report",
        );
    }

    #[rstest]
    fn test_tracked_fill_on_accepted_order_skips_synth_accept() {
        // Already accepted via HTTP ack: the tracked fill emits only OrderFilled,
        // no duplicate accept.
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-FILL-200");
        let strategy_id = StrategyId::from("S-QUOTER");

        let mut inner = OcmState::default();
        inner
            .register_submission(client_order_id, strategy_id)
            .unwrap();
        inner.mark_accepted(client_order_id); // already accepted via HTTP place ack
        let ocm_state = Arc::new(Mutex::new(inner));

        let (emitter, mut rx) = emitter_with_receiver(account_id);
        let rfo = make_customer_order_ref(client_order_id.as_str());
        let uo = fill_unmatched_order("bet_fill2", Some(rfo), Decimal::new(10, 0));

        let processed = BetfairExecutionClient::process_unmatched_order(
            &uo,
            InstrumentId::from("1.234567-12345-0.0.BETFAIR"),
            account_id,
            Currency::from("GBP"),
            &emitter,
            &ocm_state,
            UnixNanos::default(),
            UnixNanos::default(),
        );

        assert!(processed);

        match rx.try_recv().expect("expected a filled event") {
            ExecutionEvent::Order(OrderEventAny::Filled(filled)) => {
                assert_eq!(filled.client_order_id, client_order_id);
                assert_eq!(filled.last_qty.as_decimal(), Decimal::new(10, 0));
            }
            other => panic!("expected OrderFilled with no preceding accept, was {other:?}"),
        }

        assert!(
            rx.try_recv().is_err(),
            "already-accepted order must not re-synthesize OrderAccepted",
        );
    }

    #[rstest]
    fn test_rule4_average_restatement_keeps_filled_quantity_and_original_void_price() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-RULE4");
        let strategy_id = StrategyId::from("S-RULE4");
        let instrument_id = InstrumentId::from("1.234567-12345-0.0.BETFAIR");
        let mut inner = OcmState::default();
        inner
            .register_submission(client_order_id, strategy_id)
            .unwrap();
        let state = Arc::new(Mutex::new(inner));
        let (emitter, mut rx) = emitter_with_receiver(account_id);
        let rfo = make_customer_order_ref(client_order_id.as_str());
        let mut uo = fill_unmatched_order("bet-rule4", Some(rfo), Decimal::from(2));
        uo.s = Decimal::from(2);
        uo.status = crate::common::enums::StreamingOrderStatus::ExecutionComplete;
        uo.avp = Some(Decimal::from(12));

        assert!(BetfairExecutionClient::process_unmatched_order(
            &uo,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(1),
            UnixNanos::from(1),
        ));
        let opened = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();

        let accepted = opened.iter().find_map(|event| match event {
            ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) => Some(*accepted),
            _ => None,
        });

        let filled = opened.iter().find_map(|event| match event {
            ExecutionEvent::Order(OrderEventAny::Filled(filled)) => Some(filled.clone()),
            _ => None,
        });

        let accepted = accepted.expect("synthesized accept");
        let filled = filled.expect("initial fill");

        uo.avp = Some(Decimal::new(947, 2));
        assert!(BetfairExecutionClient::process_unmatched_order(
            &uo,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(2),
            UnixNanos::from(2),
        ));

        let restatement = match rx.try_recv().expect("price restatement") {
            ExecutionEvent::Order(OrderEventAny::Filled(filled)) => filled,
            other => panic!("expected a price restatement, was {other:?}"),
        };

        assert!(rx.try_recv().is_err());

        let repeat = BetfairExecutionClient::process_unmatched_order(
            &uo,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(3),
            UnixNanos::from(3),
        );
        assert!(!repeat);
        assert!(rx.try_recv().is_err());

        uo.sm = Some(Decimal::ZERO);
        uo.sv = Some(Decimal::from(2));
        assert!(BetfairExecutionClient::process_unmatched_order(
            &uo,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(4),
            UnixNanos::from(4),
        ));

        let voided = std::iter::from_fn(|| rx.try_recv().ok()).find_map(|event| match event {
            ExecutionEvent::Order(OrderEventAny::FillVoided(voided)) => Some(voided),
            _ => None,
        });

        let voided = voided.expect("fill void");

        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TESTER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("2.00"))
            .price(Price::from("12.00"))
            .build();
        order.apply(OrderEventAny::Accepted(accepted)).unwrap();
        order.apply(OrderEventAny::Filled(filled.clone())).unwrap();
        order
            .apply(OrderEventAny::Filled(restatement.clone()))
            .unwrap();

        let audusd = audusd_sim();
        let position_id = PositionId::from("P-RULE4");
        let mut opening = filled.clone();
        opening.instrument_id = audusd.id();
        opening.position_id = Some(position_id);
        let mut restated_fill = restatement.clone();
        restated_fill.instrument_id = audusd.id();
        restated_fill.position_id = Some(position_id);
        let mut position = Position::new(&InstrumentAny::CurrencyPair(audusd), opening);
        position.apply(&restated_fill);

        assert_eq!(restatement.trade_id, filled.trade_id);
        assert_eq!(restatement.last_qty.as_decimal(), dec!(2));
        assert_eq!(restatement.last_px.as_decimal(), dec!(9.47));
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.filled_qty().as_decimal(), dec!(2));
        assert!(order.leaves_qty().is_zero());
        assert_eq!(order.avg_px(), Some(dec!(9.47)));
        assert_eq!(filled.last_px.as_decimal(), dec!(12));
        assert_eq!(position.quantity.as_decimal(), dec!(2));
        assert_eq!(position.avg_px_open, restatement.last_px.as_decimal());
        assert_eq!(position.events[0].last_px, filled.last_px);
        assert_eq!(voided.trade_id, filled.trade_id);
        assert_eq!(voided.last_px, filled.last_px);
        order.apply(OrderEventAny::FillVoided(voided)).unwrap();
    }

    #[rstest]
    fn test_rule4_restatement_prices_later_fill_from_corrected_average() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-RULE4-PARTIAL");
        let strategy_id = StrategyId::from("S-RULE4");
        let instrument_id = InstrumentId::from("1.234567-12345-0.0.BETFAIR");
        let mut inner = OcmState::default();
        inner
            .register_submission(client_order_id, strategy_id)
            .unwrap();
        inner.mark_accepted(client_order_id);
        let state = Arc::new(Mutex::new(inner));
        let (emitter, mut rx) = emitter_with_receiver(account_id);
        let rfo = make_customer_order_ref(client_order_id.as_str());
        let mut uo = fill_unmatched_order("bet-rule4-partial", Some(rfo), Decimal::from(2));
        uo.s = Decimal::from(4);
        uo.avp = Some(Decimal::from(12));

        assert!(BetfairExecutionClient::process_unmatched_order(
            &uo,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(1),
            UnixNanos::from(1),
        ));
        let _ = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();

        uo.avp = Some(Decimal::new(947, 2));
        assert!(BetfairExecutionClient::process_unmatched_order(
            &uo,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(2),
            UnixNanos::from(2),
        ));
        let _ = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();

        uo.sm = Some(Decimal::from(4));
        uo.avp = Some(Decimal::from(10));
        assert!(BetfairExecutionClient::process_unmatched_order(
            &uo,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(3),
            UnixNanos::from(3),
        ));

        let later = match rx.try_recv().expect("later fill") {
            ExecutionEvent::Order(OrderEventAny::Filled(filled)) => filled,
            other => panic!("expected the later fill, was {other:?}"),
        };

        // (10 * 4 - 9.47 * 2) / 2 = 10.53
        assert_eq!(later.last_qty.as_decimal(), dec!(2));
        assert_eq!(later.last_px.as_decimal(), dec!(10.53));
    }

    #[rstest]
    fn test_ocm_state_suppress_cancel_for_replaced() {
        let mut state = OcmState::default();
        let client_oid = ClientOrderId::from("O-001");

        state.replaced_venue_order_ids.insert("old_bet".to_string());
        assert!(state.should_suppress_cancel(&client_oid, "old_bet"));
        assert!(!state.should_suppress_cancel(&client_oid, "new_bet"));
    }

    #[rstest]
    fn test_ocm_state_suppress_cancel_for_pending_replace() {
        let mut state = OcmState::default();
        let client_oid = ClientOrderId::from("O-001");

        state.register_pending_replace(client_oid, "old_bet".to_string(), None);

        assert!(state.should_suppress_cancel(&client_oid, "old_bet"));
        assert!(!state.should_suppress_cancel(&client_oid, "other_bet"));
    }

    #[rstest]
    fn test_ocm_state_retains_terminal_with_pending_replace() {
        let mut state = OcmState::default();
        let client_oid = ClientOrderId::from("O-001");

        state.register_order_ref(client_oid).unwrap();
        state.register_pending_replace(client_oid, "old_bet".to_string(), None);

        state.retain_terminal_order(client_oid, "old_bet");
        let rfo = make_customer_order_ref(client_oid.as_str());
        assert!(state.resolve_client_order_id(Some(&rfo)).is_some());
    }

    #[rstest]
    fn test_ocm_state_retains_terminal_without_pending() {
        let mut state = OcmState::default();
        let client_oid = ClientOrderId::from("O-001");

        state.register_order_ref(client_oid).unwrap();

        state.retain_terminal_order(client_oid, "bet-1");
        let rfo = make_customer_order_ref(client_oid.as_str());
        assert_eq!(state.resolve_client_order_id(Some(&rfo)), Some(client_oid));
    }

    #[rstest]
    fn test_ocm_state_sync_from_orders() {
        let mut state = OcmState::default();

        let orders = vec![
            OrderSyncEntry {
                bet_id: "bet1".to_string(),
                venue_order_ids: vec!["bet1".to_string()],
                client_order_id: ClientOrderId::from("O-001"),
                strategy_id: StrategyId::from("S-001"),
                filled_qty: Decimal::new(10, 0),
                avg_px: Decimal::new(25, 1),
                is_closed: false,
                trade_ids: Vec::new(),
            },
            OrderSyncEntry {
                bet_id: "bet2".to_string(),
                venue_order_ids: vec!["bet2".to_string()],
                client_order_id: ClientOrderId::from("O-002"),
                strategy_id: StrategyId::from("S-001"),
                filled_qty: Decimal::new(5, 0),
                avg_px: Decimal::new(30, 1),
                is_closed: true,
                trade_ids: Vec::new(),
            },
        ];

        state.sync_from_orders(&orders);

        let open_client_order_id = ClientOrderId::from("O-001");
        let rfo1 = make_customer_order_ref("O-001");
        assert_eq!(
            state.resolve_client_order_id(Some(&rfo1)),
            Some(open_client_order_id),
        );
        assert_eq!(
            state.order_strategy_id(&open_client_order_id),
            Some(StrategyId::from("S-001")),
        );
        assert!(!state.mark_accepted(open_client_order_id));

        assert!(state.terminal_orders.contains("bet2"));
        let rfo2 = make_customer_order_ref("O-002");
        assert_eq!(
            state.resolve_client_order_id(Some(&rfo2)),
            Some(ClientOrderId::from("O-002")),
        );
        assert_eq!(
            state.order_strategy_id(&ClientOrderId::from("O-002")),
            Some(StrategyId::from("S-001")),
        );
    }

    #[rstest]
    fn test_sync_ocm_state_preserves_per_bet_fill_cursors_after_replace() {
        let trader_id = TraderId::from("TESTER-001");
        let strategy_id = StrategyId::from("S-001");
        let instrument_id = InstrumentId::from("1.234567-12345-0.0.BETFAIR");
        let client_order_id = ClientOrderId::from("O-SYNC-REPLACE");
        let account_id = AccountId::from("BETFAIR-001");
        let old_bet_id = VenueOrderId::from("old-bet");
        let new_bet_id = VenueOrderId::from("new-bet");
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .quantity(Quantity::from(10))
            .price(Price::from("3.0"))
            .build();
        order
            .apply(OrderEventAny::Submitted(OrderSubmitted::new(
                trader_id,
                strategy_id,
                instrument_id,
                client_order_id,
                account_id,
                UUID4::new(),
                UnixNanos::from(1),
                UnixNanos::from(1),
                None,
            )))
            .unwrap();
        order
            .apply(OrderEventAny::Filled(OrderFilled::new(
                trader_id,
                strategy_id,
                instrument_id,
                client_order_id,
                old_bet_id,
                account_id,
                TradeId::from("old-bet-2"),
                OrderSide::Buy,
                OrderType::Limit,
                Quantity::from(2),
                Price::from("3.0"),
                Currency::GBP(),
                LiquiditySide::Maker,
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(2),
                false,
                None,
                None,
                None,
                None,
            )))
            .unwrap();
        order
            .apply(OrderEventAny::Updated(OrderUpdated::new(
                trader_id,
                strategy_id,
                instrument_id,
                client_order_id,
                Quantity::from(4),
                UUID4::new(),
                UnixNanos::from(3),
                UnixNanos::from(3),
                false,
                Some(new_bet_id),
                Some(account_id),
                Some(Price::from("4.0")),
                None,
                None,
                false,
                None,
            )))
            .unwrap();
        order
            .apply(OrderEventAny::Filled(OrderFilled::new(
                trader_id,
                strategy_id,
                instrument_id,
                client_order_id,
                new_bet_id,
                account_id,
                TradeId::from("new-bet-1"),
                OrderSide::Buy,
                OrderType::Limit,
                Quantity::from(1),
                Price::from("4.0"),
                Currency::GBP(),
                LiquiditySide::Taker,
                UUID4::new(),
                UnixNanos::from(4),
                UnixNanos::from(4),
                false,
                None,
                None,
                None,
                None,
            )))
            .unwrap();

        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_order(order, None, Some(ClientId::from("BETFAIR-SYNC")), false)
            .unwrap();
        let config = BetfairExecutionClientConfig::default();
        let core = ExecutionClientCore::new(
            trader_id,
            ClientId::from("BETFAIR-SYNC"),
            *BETFAIR_VENUE,
            OmsType::Netting,
            account_id,
            AccountType::Betting,
            None,
            cache,
        );
        let credential = BetfairCredential::new(
            "username".to_string(),
            "password".to_string(),
            "app-key".to_string(),
        );
        let http_client =
            BetfairHttpClient::new(credential.clone(), None, None, None, None, None, None).unwrap();
        let client = BetfairExecutionClient::new(
            core,
            http_client,
            credential,
            config.stream_config(),
            config,
            Currency::GBP(),
        )
        .unwrap();

        client.sync_ocm_state_from_cache();

        let mut state = client.ocm_state.lock();
        let old_increment = state.fill_tracker.advance_cumulative_fill(
            old_bet_id.as_str(),
            Decimal::from(3),
            Some(Decimal::from(3)),
            Decimal::from(3),
        );
        let current_replay = state.fill_tracker.advance_cumulative_fill(
            new_bet_id.as_str(),
            Decimal::ONE,
            Some(Decimal::from(4)),
            Decimal::from(4),
        );

        assert_eq!(state.order_strategy_id(&client_order_id), Some(strategy_id),);
        assert!(!state.mark_accepted(client_order_id));
        assert_eq!(
            state.client_order_id_by_venue_order_id(old_bet_id.as_str()),
            Some(client_order_id),
        );
        assert_eq!(
            old_increment.map(|(_, quantity, price)| (quantity, price)),
            Some((Quantity::from(1), Price::from("3.0"))),
        );
        assert_eq!(current_replay, None);
    }

    #[rstest]
    fn test_sync_ocm_state_closed_order_limit_counts_only_venue_identities() {
        let trader_id = TraderId::from("TESTER-001");
        let strategy_id = StrategyId::from("S-001");
        let instrument_id = InstrumentId::from("1.234567-12345-0.0.BETFAIR");
        let client_order_id = ClientOrderId::from("O-RETAINED-TERMINAL");
        let account_id = AccountId::from("BETFAIR-001");
        let venue_order_id = VenueOrderId::from("retained-terminal-bet");
        let client_id = ClientId::from("BETFAIR-SYNC");
        let mut retained = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .quantity(Quantity::from(10))
            .price(Price::from("3.0"))
            .build();
        retained
            .apply(OrderEventAny::Accepted(OrderAccepted::new(
                trader_id,
                strategy_id,
                instrument_id,
                client_order_id,
                venue_order_id,
                account_id,
                UUID4::new(),
                UnixNanos::from(1),
                UnixNanos::from(1),
                false,
                None,
            )))
            .unwrap();
        retained
            .apply(OrderEventAny::Canceled(OrderCanceled::new(
                trader_id,
                strategy_id,
                instrument_id,
                client_order_id,
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(2),
                false,
                Some(venue_order_id),
                Some(account_id),
                None,
                None,
            )))
            .unwrap();

        let mut cache = Cache::default();
        cache
            .add_order(retained, None, Some(client_id), false)
            .unwrap();

        for index in 0..OcmState::DEDUP_RETENTION {
            let denied_client_order_id = ClientOrderId::from(format!("O-DENIED-{index}"));
            let mut denied = OrderTestBuilder::new(OrderType::Limit)
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(denied_client_order_id)
                .quantity(Quantity::from(10))
                .price(Price::from("3.0"))
                .build();
            denied
                .apply(OrderEventAny::Denied(OrderDenied::new(
                    trader_id,
                    strategy_id,
                    instrument_id,
                    denied_client_order_id,
                    Ustr::from("not placed"),
                    UUID4::new(),
                    UnixNanos::from(index as u64 + 3),
                    UnixNanos::from(index as u64 + 3),
                    None,
                )))
                .unwrap();
            cache
                .add_order(denied, None, Some(client_id), false)
                .unwrap();
        }

        let cache = Rc::new(RefCell::new(cache));
        let config = BetfairExecutionClientConfig::default();
        let core = ExecutionClientCore::new(
            trader_id,
            client_id,
            *BETFAIR_VENUE,
            OmsType::Netting,
            account_id,
            AccountType::Betting,
            None,
            cache,
        );
        let credential = BetfairCredential::new(
            "username".to_string(),
            "password".to_string(),
            "app-key".to_string(),
        );
        let http_client =
            BetfairHttpClient::new(credential.clone(), None, None, None, None, None, None).unwrap();
        let client = BetfairExecutionClient::new(
            core,
            http_client,
            credential,
            config.stream_config(),
            config,
            Currency::GBP(),
        )
        .unwrap();

        client.sync_ocm_state_from_cache();

        let state = client.ocm_state.lock();
        assert_eq!(
            state.client_order_id_by_venue_order_id(venue_order_id.as_str()),
            Some(client_order_id),
        );
        assert_eq!(state.order_strategy_id(&client_order_id), Some(strategy_id));
        assert!(state.terminal_orders.contains(venue_order_id.as_str()));
        assert!(state.is_retained_terminal_order(&client_order_id));
    }

    #[rstest]
    fn test_sync_cached_fills_restores_terminal_void_cursor() {
        let trader_id = TraderId::from("TESTER-001");
        let strategy_id = StrategyId::from("S-001");
        let instrument_id = InstrumentId::from("1.234567-12345-0.0.BETFAIR");
        let client_order_id = ClientOrderId::from("O-SYNC-VOID");
        let account_id = AccountId::from("BETFAIR-001");
        let venue_order_id = VenueOrderId::from("voided-bet");
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .quantity(Quantity::from(10))
            .price(Price::from("3.0"))
            .build();
        order
            .apply(OrderEventAny::Accepted(OrderAccepted::new(
                trader_id,
                strategy_id,
                instrument_id,
                client_order_id,
                venue_order_id,
                account_id,
                UUID4::new(),
                UnixNanos::from(1),
                UnixNanos::from(1),
                false,
                None,
            )))
            .unwrap();
        order
            .apply(OrderEventAny::FillVoided(OrderFillVoided::new(
                trader_id,
                strategy_id,
                instrument_id,
                client_order_id,
                venue_order_id,
                account_id,
                Ustr::from("voided-bet-sv"),
                TradeId::from("VOID-voided-bet"),
                Quantity::from(4),
                None,
                OrderSide::Buy,
                OrderType::Limit,
                Price::from("3.0"),
                Currency::GBP(),
                LiquiditySide::NoLiquiditySide,
                None,
                None,
                None,
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(2),
                false,
                false,
                None,
            )))
            .unwrap();

        let mut state = OcmState::default();
        state.sync_from_orders(&[BetfairExecutionClient::order_sync_entry(&order).unwrap()]);
        BetfairExecutionClient::sync_cached_fills(&mut state, [&order]);
        let mut replay = cancel_unmatched_order(venue_order_id.as_str(), None);
        replay.s = Decimal::from(10);
        replay.sc = None;
        replay.sm = Some(Decimal::ZERO);
        replay.sv = Some(Decimal::from(4));

        assert_eq!(order.status(), OrderStatus::Voided);
        assert_eq!(order.voided_qty(), Quantity::from(4));
        assert!(!state.fill_tracker.has_unseen_fill_void(&replay));
        assert!(state.fill_tracker.maybe_fill_voids(&replay).is_empty());

        replay.sv = Some(Decimal::from(6));
        let state = Arc::new(Mutex::new(state));
        let (emitter, mut rx) = emitter_with_receiver(account_id);
        let processed = BetfairExecutionClient::process_unmatched_order(
            &replay,
            instrument_id,
            account_id,
            Currency::GBP(),
            &emitter,
            &state,
            UnixNanos::from(3),
            UnixNanos::from(3),
        );
        let fill_voided = match rx.try_recv().unwrap() {
            ExecutionEvent::Order(OrderEventAny::FillVoided(fill_voided)) => fill_voided,
            other => panic!("expected cache-restored direct fill void, was {other:?}"),
        };

        assert!(processed);
        assert_eq!(fill_voided.client_order_id, client_order_id);
        assert_eq!(fill_voided.strategy_id, strategy_id);
        assert_eq!(fill_voided.venue_order_id, venue_order_id);
        assert_eq!(fill_voided.voided_qty, Quantity::from(6));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_reconnect_signal_not_sent_on_initial_connection() {
        let has_initial_connection = Arc::new(AtomicBool::new(false));
        let (reconnect_tx, mut reconnect_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

        let has_initial = Arc::clone(&has_initial_connection);
        let handler = move |_data: &[u8]| {
            if has_initial.swap(true, Ordering::SeqCst) {
                let _ = reconnect_tx.send(());
            }
        };

        // First connection message: no signal
        handler(br#"{"op":"connection","connectionId":"abc"}"#);
        assert!(reconnect_rx.try_recv().is_err());
        assert!(has_initial_connection.load(Ordering::SeqCst));
    }

    #[rstest]
    fn test_reconnect_signal_sent_on_subsequent_connection() {
        let has_initial_connection = Arc::new(AtomicBool::new(false));
        let (reconnect_tx, mut reconnect_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

        let has_initial = Arc::clone(&has_initial_connection);
        let tx = reconnect_tx;
        let handler = move |_data: &[u8]| {
            if has_initial.swap(true, Ordering::SeqCst) {
                let _ = tx.send(());
            }
        };

        // First connection: no signal
        handler(br#"{"op":"connection","connectionId":"abc"}"#);
        assert!(reconnect_rx.try_recv().is_err());

        // Second connection: signal sent
        handler(br#"{"op":"connection","connectionId":"def"}"#);
        assert!(reconnect_rx.try_recv().is_ok());

        // Third connection: signal sent again
        handler(br#"{"op":"connection","connectionId":"ghi"}"#);
        assert!(reconnect_rx.try_recv().is_ok());
    }

    #[rstest]
    fn test_reconnect_sets_reconciliation_gate() {
        let pending_resync = Arc::new(AtomicBool::new(false));
        let reconciliation_gate = Arc::new(ReconciliationGate::default());
        let (reconnect_tx, mut reconnect_rx) = tokio::sync::mpsc::unbounded_channel();
        let handler = ocm_reconnect_handler(
            reconnect_tx,
            Arc::clone(&pending_resync),
            Arc::clone(&reconciliation_gate),
        );

        handler(stream_decode(br#"{"op":"connection","connectionId":"first"}"#).unwrap());
        assert!(reconnect_rx.try_recv().is_err());
        assert!(!pending_resync.load(Ordering::Acquire));
        assert!(!reconciliation_gate.is_halted());

        handler(stream_decode(br#"{"op":"connection","connectionId":"second"}"#).unwrap());
        assert!(reconnect_rx.try_recv().is_err());
        handler(
            stream_decode(br#"{"op":"ocm","id":2,"pt":1000,"ct":"RESUB_DELTA","oc":[]}"#).unwrap(),
        );
        assert_eq!(reconnect_rx.try_recv().unwrap(), 1);
        handler(
            stream_decode(br#"{"op":"ocm","id":2,"pt":1001,"ct":"RESUB_DELTA","oc":[]}"#).unwrap(),
        );
        assert!(reconnect_rx.try_recv().is_err());
        assert!(pending_resync.load(Ordering::Acquire));
        assert!(reconciliation_gate.is_halted());
    }

    #[rstest]
    fn test_first_connection_after_transport_loss_schedules_reconciliation() {
        let pending_resync = Arc::new(AtomicBool::new(false));
        let reconciliation_gate = Arc::new(ReconciliationGate::default());
        let (reconnect_tx, mut reconnect_rx) = tokio::sync::mpsc::unbounded_channel();
        let handler = ocm_reconnect_handler(
            reconnect_tx,
            Arc::clone(&pending_resync),
            Arc::clone(&reconciliation_gate),
        );

        assert_eq!(reconciliation_gate.halt(), 1);
        handler(stream_decode(br#"{"op":"connection","connectionId":"replacement"}"#).unwrap());
        assert!(reconnect_rx.try_recv().is_err());
        handler(
            stream_decode(br#"{"op":"ocm","id":2,"pt":1000,"ct":"SUB_IMAGE","oc":[]}"#).unwrap(),
        );

        assert_eq!(reconnect_rx.try_recv().unwrap(), 1);
        assert!(pending_resync.load(Ordering::Acquire));
        assert!(reconciliation_gate.is_halted());
    }

    #[rstest]
    fn test_new_503_epoch_supersedes_in_flight_recovery() {
        let pending_resync = Arc::new(AtomicBool::new(false));
        let reconciliation_gate = Arc::new(ReconciliationGate::default());
        let (reconnect_tx, mut reconnect_rx) = tokio::sync::mpsc::unbounded_channel();
        let handler = ocm_reconnect_handler(
            reconnect_tx,
            Arc::clone(&pending_resync),
            Arc::clone(&reconciliation_gate),
        );

        handler(
            stream_decode(br#"{"op":"ocm","id":2,"pt":1000,"ct":"HEARTBEAT","status":503}"#)
                .unwrap(),
        );
        handler(stream_decode(br#"{"op":"ocm","id":2,"pt":1001,"ct":"HEARTBEAT"}"#).unwrap());
        let stale = reconnect_rx.try_recv().unwrap();

        handler(
            stream_decode(br#"{"op":"ocm","id":2,"pt":1002,"ct":"HEARTBEAT","status":503}"#)
                .unwrap(),
        );
        let current = reconciliation_gate.current_generation();
        handler(
            stream_decode(br#"{"op":"ocm","id":2,"pt":1003,"ct":"HEARTBEAT","status":503}"#)
                .unwrap(),
        );

        assert_ne!(current, stale);
        assert_eq!(reconciliation_gate.current_generation(), current);
        assert!(
            !reconciliation_gate
                .commit(stale, || panic!("stale reconciliation must not publish"))
                .unwrap()
        );

        handler(stream_decode(br#"{"op":"ocm","id":2,"pt":1004,"ct":"HEARTBEAT"}"#).unwrap());
        assert_eq!(reconnect_rx.try_recv().unwrap(), current);
        assert!(pending_resync.load(Ordering::Acquire));
        assert!(reconciliation_gate.is_halted());
    }

    fn ocm_reconnect_handler(
        reconnect_tx: tokio::sync::mpsc::UnboundedSender<u64>,
        pending_resync: Arc<AtomicBool>,
        reconciliation_gate: Arc<ReconciliationGate>,
    ) -> StreamMessageHandler {
        let account_id = AccountId::from("BETFAIR-001");
        let (emitter, _execution_rx) = emitter_with_receiver(account_id);
        let (data_tx, _data_rx) = tokio::sync::mpsc::unbounded_channel();
        let (account_refresh_tx, _account_refresh_rx) = tokio::sync::mpsc::unbounded_channel();

        BetfairExecutionClient::create_ocm_handler(
            emitter,
            account_id,
            Currency::GBP(),
            Arc::new(Mutex::new(OcmState::default())),
            data_tx.into(),
            None,
            false,
            reconnect_tx,
            Arc::new(AtomicU64::new(0)),
            pending_resync,
            reconciliation_gate,
            Arc::new(Mutex::new(Vec::new())),
            account_refresh_tx,
            get_atomic_clock_realtime(),
        )
    }

    #[rstest]
    fn test_reconciliation_gate_rejects_stale_completion() {
        let gate = ReconciliationGate::default();

        let stale = gate.halt();
        let current = gate.halt();

        assert!(gate.is_halted());
        assert!(
            !gate
                .commit(stale, || panic!("stale reconciliation must not publish"))
                .unwrap()
        );
        assert!(gate.is_halted());
        assert!(gate.commit(current, || Ok(())).unwrap());
        assert!(!gate.is_halted());
    }

    #[rstest]
    fn test_reconciliation_gate_publish_failure_stays_halted() {
        let gate = ReconciliationGate::default();
        let generation = gate.halt();

        let result = gate.commit(generation, || anyhow::bail!("receiver closed"));

        assert!(result.is_err());
        assert!(gate.is_halted());
        assert_eq!(gate.current_generation(), generation);
    }

    #[rstest]
    #[case::unbounded(None, None, vec![0, 1, 2, 3, 4])]
    #[case::lower_bound(Some(1), None, vec![1, 2, 3, 4])]
    #[case::bounded(Some(1), Some(3), vec![1, 2, 3])]
    fn test_snapshot_fill_lookback_preserves_order_coverage(
        #[case] start: Option<usize>,
        #[case] end: Option<usize>,
        #[case] expected: Vec<usize>,
    ) {
        let dates = [
            "2026-09-17T10:00:00.000Z",
            "2026-09-17T10:00:00.001Z",
            "2026-09-17T10:00:00.002Z",
            "2026-09-17T10:00:00.003Z",
            "2026-09-17T10:00:00.004Z",
        ];
        let data = load_test_json("rest/list_current_orders_execution_complete.json");
        let response: CurrentOrderSummaryReport = parse_jsonrpc(&data);
        let account_id = AccountId::from("BETFAIR-001");
        let (emitter, _receiver) = emitter_with_receiver(account_id);
        let mut orders = Vec::new();

        for (index, date) in dates.iter().enumerate() {
            let mut order = response.current_orders[1].clone();
            order.bet_id = format!("bet-{index}");
            order.matched_date = Some((*date).to_string());
            orders.push(order);
        }

        let mut unmatched = response.current_orders[0].clone();
        unmatched.bet_id = "unmatched".to_string();
        orders.push(unmatched);

        let reports = orders
            .iter()
            .map(|order| {
                parse_current_order_report(order, account_id, UnixNanos::default()).unwrap()
            })
            .collect();

        let mut eligible = orders.clone();
        retain_snapshot_fill_orders(
            &mut eligible,
            start.map(|index| parse_betfair_timestamp(dates[index]).unwrap()),
            end.map(|index| parse_betfair_timestamp(dates[index]).unwrap()),
        )
        .unwrap();
        let mut state = OcmState::default();

        let (snapshot, updates) = MassStatusSnapshot {
            client_id: ClientId::from("BETFAIR"),
            account_id,
            currency: Currency::GBP(),
            ts_init: UnixNanos::default(),
            order_reports: reports,
            active_quantities: AHashMap::new(),
            voided_quantities: AHashMap::new(),
            fill_orders: eligible,
            account_state: None,
        }
        .build(&mut state, &emitter)
        .unwrap();

        assert_eq!(snapshot.order_reports().len(), orders.len());
        assert_eq!(snapshot.fill_reports().len(), expected.len());
        assert!(updates.is_empty());

        for (index, order) in orders.iter().enumerate() {
            assert_eq!(
                state.fill_tracker.has_fill_lots(&order.bet_id),
                expected.contains(&index)
            );
        }

        // A later unbounded request must still deliver every excluded increment
        retain_snapshot_fill_orders(&mut orders, None, None).unwrap();
        let fills = build_incremental_fill_reports(
            &orders,
            &mut state.fill_tracker,
            account_id,
            Currency::GBP(),
            UnixNanos::default(),
        )
        .unwrap();
        let actual = fills
            .iter()
            .map(|fill| fill.venue_order_id.to_string())
            .collect::<Vec<_>>();
        let remaining = (0..dates.len())
            .filter(|index| !expected.contains(index))
            .map(|index| format!("bet-{index}"))
            .collect::<Vec<_>>();
        assert_eq!(actual, remaining);
    }

    #[rstest]
    fn test_snapshot_voided_only_order_does_not_create_fill() {
        let data = load_test_json("rest/list_current_orders_execution_complete.json");
        let response: CurrentOrderSummaryReport = parse_jsonrpc(&data);
        let mut order = response.current_orders[1].clone();
        order.size_matched = Some(Decimal::ZERO);
        order.size_voided = Some(Decimal::from(10));
        let account_id = AccountId::from("BETFAIR-001");
        let (emitter, _receiver) = emitter_with_receiver(account_id);
        let report = parse_current_order_report(&order, account_id, UnixNanos::default()).unwrap();
        let mut orders = vec![order.clone()];
        retain_snapshot_fill_orders(&mut orders, None, None).unwrap();
        let mut state = OcmState::default();

        let (snapshot, updates) = MassStatusSnapshot {
            client_id: ClientId::from("BETFAIR"),
            account_id,
            currency: Currency::GBP(),
            ts_init: UnixNanos::default(),
            order_reports: vec![report],
            active_quantities: AHashMap::new(),
            voided_quantities: AHashMap::new(),
            fill_orders: orders,
            account_state: None,
        }
        .build(&mut state, &emitter)
        .unwrap();

        let actual = &snapshot.order_reports()[&VenueOrderId::from(order.bet_id.as_str())];
        assert_eq!(actual.order_status, OrderStatus::Voided);
        assert_eq!(actual.filled_qty, Quantity::from(0));
        assert!(snapshot.fill_reports().is_empty());
        assert!(updates.is_empty());
        assert!(!state.fill_tracker.has_fill_lots(&order.bet_id));
        let mut replay = fill_unmatched_order(&order.bet_id, None, Decimal::ZERO);
        replay.sv = Some(Decimal::from(10));
        assert!(!state.fill_tracker.has_unseen_fill_void(&replay));
    }

    #[rstest]
    fn test_unpublished_recovery_does_not_advance_fill_tracker() {
        let gate = ReconciliationGate::default();
        let generation = gate.halt();
        let account_id = AccountId::from("BETFAIR-001");
        let (emitter, receiver) = emitter_with_receiver(account_id);
        drop(receiver);
        let ocm_state = Arc::new(Mutex::new(OcmState::default()));
        let data = load_test_json("rest/list_current_orders_execution_complete.json");
        let response: CurrentOrderSummaryReport = parse_jsonrpc(&data);
        let mut fill_order = response.current_orders[1].clone();
        fill_order.bet_id = "bet-unpublished".to_string();

        let recovery = || MassStatusSnapshot {
            client_id: ClientId::from("BETFAIR"),
            account_id,
            currency: Currency::GBP(),
            ts_init: UnixNanos::default(),
            order_reports: Vec::new(),
            active_quantities: AHashMap::new(),
            voided_quantities: AHashMap::new(),
            fill_orders: vec![fill_order.clone()],
            account_state: None,
        };

        let result =
            commit_post_reconnect_mass_status(&gate, generation, &ocm_state, &emitter, recovery());

        assert!(result.is_err());
        assert!(gate.is_halted());
        assert!(
            !ocm_state
                .lock()
                .fill_tracker
                .has_fill_lots("bet-unpublished")
        );
        let (emitter, mut receiver) = emitter_with_receiver(account_id);
        let committed =
            commit_post_reconnect_mass_status(&gate, generation, &ocm_state, &emitter, recovery())
                .unwrap();

        let published = match receiver.try_recv().unwrap() {
            ExecutionEvent::Report(ExecutionReport::MassStatus(status)) => status,
            other => panic!("expected retried mass status, was {other:?}"),
        };

        let fills = published.fill_reports();
        let fill = &fills[&VenueOrderId::from("bet-unpublished")][0];
        assert_eq!(
            committed.map(|(orders, fills, _)| (orders, fills)),
            Some((0, 1))
        );
        assert_eq!(fill.last_qty, Quantity::from(10));
        assert_eq!(fill.trade_id, TradeId::from("bet-unpublished-10.00"));
        assert!(!gate.is_halted());

        let generation = gate.halt();
        let repeated =
            commit_post_reconnect_mass_status(&gate, generation, &ocm_state, &emitter, recovery())
                .unwrap();
        assert_eq!(
            repeated.map(|(orders, fills, _)| (orders, fills)),
            Some((0, 0))
        );
    }

    #[rstest]
    fn test_invalid_recovery_does_not_publish_or_advance_fill_tracker() {
        let gate = ReconciliationGate::default();
        let generation = gate.halt();
        let account_id = AccountId::from("BETFAIR-001");
        let (emitter, mut receiver) = emitter_with_receiver(account_id);
        let ocm_state = Arc::new(Mutex::new(OcmState::default()));
        let data = load_test_json("rest/list_current_orders_execution_complete.json");
        let response: CurrentOrderSummaryReport = parse_jsonrpc(&data);
        let mut fill_order = response.current_orders[1].clone();
        fill_order.bet_id = "bet-invalid".to_string();
        fill_order.placed_date = "not-a-timestamp".to_string();

        let recovery = MassStatusSnapshot {
            client_id: ClientId::from("BETFAIR"),
            account_id,
            currency: Currency::GBP(),
            ts_init: UnixNanos::default(),
            order_reports: Vec::new(),
            active_quantities: AHashMap::new(),
            voided_quantities: AHashMap::new(),
            fill_orders: vec![fill_order],
            account_state: None,
        };

        let result =
            commit_post_reconnect_mass_status(&gate, generation, &ocm_state, &emitter, recovery);

        assert!(result.is_err());
        assert!(gate.is_halted());
        assert!(receiver.try_recv().is_err());
        assert!(!ocm_state.lock().fill_tracker.has_fill_lots("bet-invalid"));
    }

    #[rstest]
    fn test_recovery_commit_uses_current_fill_tracker() {
        let gate = ReconciliationGate::default();
        let generation = gate.halt();
        let account_id = AccountId::from("BETFAIR-001");
        let (emitter, mut receiver) = emitter_with_receiver(account_id);
        let data = load_test_json("rest/list_current_orders_execution_complete.json");
        let response: CurrentOrderSummaryReport = parse_jsonrpc(&data);
        let fill_order = response.current_orders[1].clone();
        let ocm_state = Arc::new(Mutex::new(OcmState::default()));
        assert!(
            ocm_state
                .lock()
                .fill_tracker
                .advance_cumulative_fill(
                    &fill_order.bet_id,
                    Decimal::from(5),
                    fill_order.average_price_matched,
                    fill_order.price_size.price,
                )
                .is_some()
        );

        let recovery = MassStatusSnapshot {
            client_id: ClientId::from("BETFAIR"),
            account_id,
            currency: Currency::GBP(),
            ts_init: UnixNanos::default(),
            order_reports: Vec::new(),
            active_quantities: AHashMap::new(),
            voided_quantities: AHashMap::new(),
            fill_orders: vec![fill_order.clone()],
            account_state: None,
        };

        let committed =
            commit_post_reconnect_mass_status(&gate, generation, &ocm_state, &emitter, recovery)
                .unwrap();
        let mass_status = match receiver.try_recv().unwrap() {
            ExecutionEvent::Report(ExecutionReport::MassStatus(status)) => status,
            other => panic!("expected mass status, was {other:?}"),
        };
        let fills = mass_status.fill_reports();
        let fill = &fills[&VenueOrderId::from(fill_order.bet_id.as_str())][0];

        assert_eq!(
            committed.map(|(orders, fills, _)| (orders, fills)),
            Some((0, 1))
        );
        assert_eq!(fill.last_qty, Quantity::from("5.00"));
        assert!(!gate.is_halted());
        assert!(
            ocm_state
                .lock()
                .fill_tracker
                .advance_cumulative_fill(
                    &fill_order.bet_id,
                    fill_order.size_matched.unwrap(),
                    fill_order.average_price_matched,
                    fill_order.price_size.price,
                )
                .is_none()
        );
    }

    #[rstest]
    fn test_recovery_commit_resolves_pending_reduction() {
        let gate = ReconciliationGate::default();
        let generation = gate.halt();
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-RECOVERY-REDUCTION");
        let strategy_id = StrategyId::from("S-001");
        let data = load_test_json("rest/list_current_orders_executable.json");
        let response: CurrentOrderSummaryReport = parse_jsonrpc(&data);
        let order = response.current_orders[0].clone();
        let bet_id = order.bet_id.clone();
        let mut report =
            parse_current_order_report(&order, account_id, UnixNanos::default()).unwrap();
        report.client_order_id = Some(client_order_id);
        let mut state = OcmState::default();
        state
            .register_submission(client_order_id, strategy_id)
            .unwrap();
        state.register_pending_reduction(
            client_order_id,
            bet_id.clone(),
            Quantity::from(10),
            Quantity::from(4),
        );
        let ocm_state = Arc::new(Mutex::new(state));
        let (emitter, mut receiver) = emitter_with_receiver(account_id);

        let recovery = MassStatusSnapshot {
            client_id: ClientId::from("BETFAIR"),
            account_id,
            currency: Currency::GBP(),
            ts_init: UnixNanos::default(),
            order_reports: vec![report],
            active_quantities: AHashMap::from([(bet_id.clone(), Quantity::from(4))]),
            voided_quantities: AHashMap::new(),
            fill_orders: Vec::new(),
            account_state: None,
        };

        let committed =
            commit_post_reconnect_mass_status(&gate, generation, &ocm_state, &emitter, recovery)
                .unwrap();
        let updated = match receiver.try_recv().unwrap() {
            ExecutionEvent::Order(OrderEventAny::Updated(updated)) => updated,
            other => panic!("expected reconciled order update, was {other:?}"),
        };
        let mass_status = match receiver.try_recv().unwrap() {
            ExecutionEvent::Report(ExecutionReport::MassStatus(status)) => status,
            other => panic!("expected mass status after order update, was {other:?}"),
        };

        assert_eq!(
            committed.map(|(orders, fills, _)| (orders, fills)),
            Some((0, 0))
        );
        assert!(mass_status.order_reports().is_empty());
        assert_eq!(updated.client_order_id, client_order_id);
        assert_eq!(updated.quantity, Quantity::from(4));
        assert_eq!(updated.price, None);
        assert!(updated.reconciliation);
        assert_eq!(
            ocm_state.lock().reduced_quantity(&bet_id),
            Some(Quantity::from(4)),
        );
        assert!(!gate.is_halted());
    }

    #[rstest]
    fn test_reconciliation_promotes_closed_replace_before_terminal_report() {
        let gate = ReconciliationGate::default();
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-RECOVERY-REPLACE-CLOSED");
        let strategy_id = StrategyId::from("S-001");
        let old_bet_id = "old-bet";
        let new_bet_id = "new-bet";
        let mut old_order = make_summary(
            old_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        old_order.size_remaining = Some(Decimal::ZERO);
        old_order.size_cancelled = Some(Decimal::from(10));
        old_order.customer_order_ref = Some(make_customer_order_ref(client_order_id.as_str()));
        let mut old_report =
            parse_current_order_report(&old_order, account_id, UnixNanos::default()).unwrap();
        old_report.client_order_id = Some(client_order_id);
        let mut new_order = make_summary(
            new_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        new_order.size_remaining = Some(Decimal::ZERO);
        new_order.size_cancelled = Some(Decimal::from(10));
        new_order.customer_order_ref = Some(make_customer_order_ref(client_order_id.as_str()));
        let mut new_report =
            parse_current_order_report(&new_order, account_id, UnixNanos::default()).unwrap();
        new_report.client_order_id = Some(client_order_id);
        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(old_bet_id));
        state.register_pending_replace(
            client_order_id,
            old_bet_id.to_string(),
            Some(Quantity::from(10)),
        );
        state.mark_pending_replace_ambiguous(client_order_id, old_bet_id);
        let ocm_state = Arc::new(Mutex::new(state));
        let (emitter, mut receiver) = emitter_with_receiver(account_id);

        let generation = gate.halt();
        let first = commit_post_reconnect_mass_status(
            &gate,
            generation,
            &ocm_state,
            &emitter,
            MassStatusSnapshot {
                client_id: ClientId::from("BETFAIR"),
                account_id,
                currency: Currency::GBP(),
                ts_init: UnixNanos::default(),
                order_reports: vec![old_report.clone(), new_report.clone()],
                active_quantities: AHashMap::new(),
                voided_quantities: AHashMap::new(),
                fill_orders: Vec::new(),
                account_state: None,
            },
        )
        .unwrap();
        let updated = match receiver.try_recv().unwrap() {
            ExecutionEvent::Order(OrderEventAny::Updated(updated)) => updated,
            other => panic!("expected replacement update before terminal report, was {other:?}"),
        };
        let first_mass_status = match receiver.try_recv().unwrap() {
            ExecutionEvent::Report(ExecutionReport::MassStatus(status)) => status,
            other => {
                panic!("expected terminal mass status after replacement update, was {other:?}")
            }
        };

        let generation = gate.halt();
        let repeated = commit_post_reconnect_mass_status(
            &gate,
            generation,
            &ocm_state,
            &emitter,
            MassStatusSnapshot {
                client_id: ClientId::from("BETFAIR"),
                account_id,
                currency: Currency::GBP(),
                ts_init: UnixNanos::default(),
                order_reports: vec![old_report, new_report],
                active_quantities: AHashMap::new(),
                voided_quantities: AHashMap::new(),
                fill_orders: Vec::new(),
                account_state: None,
            },
        )
        .unwrap();
        let repeated_mass_status = match receiver.try_recv().unwrap() {
            ExecutionEvent::Report(ExecutionReport::MassStatus(status)) => status,
            other => panic!("closed replacement must not emit a second update, was {other:?}"),
        };
        let state = ocm_state.lock();

        assert_eq!(
            first.map(|(orders, fills, _)| (orders, fills)),
            Some((1, 0))
        );
        assert_eq!(updated.client_order_id, client_order_id);
        assert_eq!(updated.strategy_id, strategy_id);
        assert_eq!(updated.venue_order_id, Some(VenueOrderId::from(new_bet_id)));
        assert_eq!(updated.quantity, Quantity::from(10));
        assert_eq!(updated.price, Some(Price::from("2.00")));
        assert!(updated.reconciliation);
        assert_eq!(first_mass_status.order_reports().len(), 1);
        let first_report = &first_mass_status.order_reports()[&VenueOrderId::from(new_bet_id)];
        assert_eq!(first_report.client_order_id, Some(client_order_id));
        assert_eq!(first_report.order_status, OrderStatus::Canceled);
        assert_eq!(first_report.quantity, Quantity::from(10));
        assert_eq!(
            repeated.map(|(orders, fills, _)| (orders, fills)),
            Some((2, 0))
        );
        assert_eq!(repeated_mass_status.order_reports().len(), 2);
        assert!(
            repeated_mass_status
                .order_reports()
                .contains_key(&VenueOrderId::from(old_bet_id))
        );
        assert!(
            repeated_mass_status
                .order_reports()
                .contains_key(&VenueOrderId::from(new_bet_id))
        );
        assert!(receiver.try_recv().is_err());
        assert_eq!(
            state.client_order_id_by_venue_order_id(old_bet_id),
            Some(client_order_id),
        );
        assert_eq!(
            state.client_order_id_by_venue_order_id(new_bet_id),
            Some(client_order_id),
        );
        assert!(state.is_retained_terminal_order(&client_order_id));
        assert!(state.replaced_venue_order_ids.contains(old_bet_id));
        assert!(!state.pending_replace_awaits_reconciliation(&client_order_id, old_bet_id));
    }

    #[rstest]
    #[case::known(true, false, true)]
    #[case::new(false, false, false)]
    #[case::reregistered(true, true, false)]
    fn test_report_finalization_rejects_only_the_collected_replace(
        #[case] collected: bool,
        #[case] reregistered: bool,
        #[case] rejected: bool,
    ) {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-REPORT-REPLACE");
        let bet_id = "report-bet";
        let mut order = make_summary(
            bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-08-25T00:00:00Z",
        );
        order.customer_order_ref = Some(make_customer_order_ref(client_order_id.as_str()));
        let report = parse_current_order_report(&order, account_id, UnixNanos::default()).unwrap();
        let mut expected_report = report.clone();
        expected_report.client_order_id = Some(client_order_id);
        let state = Arc::new(Mutex::new(OcmState::default()));
        {
            let mut state = state.lock();
            state.restore_order(
                client_order_id,
                StrategyId::from("S-001"),
                VenueOrderId::from(bet_id),
            );
            state.register_pending_replace(
                client_order_id,
                bet_id.to_string(),
                Some(Quantity::from(10)),
            );
            state.mark_pending_replace_ambiguous(client_order_id, bet_id);
        }

        let ambiguous_replaces = if collected {
            state.lock().pending_replace_reconciliation_ids()
        } else {
            AHashMap::new()
        };

        if reregistered {
            let mut state = state.lock();
            state.take_pending_replace(client_order_id, bet_id);
            state.register_pending_replace(
                client_order_id,
                bet_id.to_string(),
                Some(Quantity::from(10)),
            );
            state.mark_pending_replace_ambiguous(client_order_id, bet_id);
        }

        let fetched = FetchedOrderStatusReports {
            orders: vec![order],
            reports: vec![report],
            ambiguous_replaces,
            ..Default::default()
        };

        let (emitter, mut receiver) = emitter_with_receiver(account_id);

        let reports = finish_order_status_reports(fetched, None, &state, Some(&emitter), true);
        let events: Vec<_> = std::iter::from_fn(|| receiver.try_recv().ok()).collect();

        assert_eq!(reports, vec![expected_report.clone()]);
        assert_eq!(
            state
                .lock()
                .pending_replace_awaits_reconciliation(&client_order_id, bet_id),
            !rejected
        );
        assert_eq!(events.len(), usize::from(rejected));

        if rejected {
            let ExecutionEvent::Order(OrderEventAny::ModifyRejected(event)) = &events[0] else {
                panic!("expected modification rejection, was {:?}", events[0]);
            };

            assert_eq!(
                *event,
                OrderModifyRejected::new(
                    emitter.trader_id(),
                    StrategyId::from("S-001"),
                    expected_report.instrument_id,
                    client_order_id,
                    Ustr::from("Original bet remained executable after ambiguous replace"),
                    event.event_id,
                    expected_report.ts_last,
                    expected_report.ts_init,
                    true,
                    Some(VenueOrderId::from(bet_id)),
                    Some(account_id),
                    None,
                )
            );
        }
    }

    #[rstest]
    fn test_report_owners_use_current_reference_resolution() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-REPORT-OWNER");
        let mut order = make_summary(
            "owner-bet",
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-08-25T00:00:00Z",
        );
        let reference = make_customer_order_ref(client_order_id.as_str());
        order.customer_order_ref = Some(reference.clone());
        let report = parse_current_order_report(&order, account_id, UnixNanos::default()).unwrap();
        let mut expected_report = report.clone();
        expected_report.client_order_id = None;
        let mut state = OcmState::default();
        state
            .customer_order_refs
            .insert(reference, CustomerOrderRefResolution::Ambiguous);
        let mut reports = vec![report];

        assign_report_owners(&mut reports, &state);

        assert_eq!(reports, vec![expected_report]);
    }

    #[rstest]
    fn test_fill_finalization_uses_current_tracker_atomically() {
        let account_id = AccountId::from("BETFAIR-001");
        let currency = Currency::GBP();
        let mut order = make_summary(
            "fill-bet",
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-08-25T00:00:00Z",
        );
        order.size_matched = Some(Decimal::from(7));
        order.average_price_matched = Some(Decimal::from(3));
        let state = Arc::new(Mutex::new(OcmState::default()));
        state.lock().fill_tracker.advance_cumulative_fill(
            "fill-bet",
            Decimal::from(4),
            Some(Decimal::from(3)),
            Decimal::from(3),
        );

        let mut invalid_order = order.clone();
        invalid_order.bet_id = "fill-invalid".to_string();
        invalid_order.placed_date = "invalid-date".to_string();
        let failed = finish_fill_reports(
            &[order.clone(), invalid_order],
            &state,
            account_id,
            currency,
            UnixNanos::default(),
        )
        .unwrap_err();

        let reports = finish_fill_reports(
            &[order.clone()],
            &state,
            account_id,
            currency,
            UnixNanos::default(),
        )
        .unwrap();
        let repeated =
            finish_fill_reports(&[order], &state, account_id, currency, UnixNanos::default())
                .unwrap();

        assert_eq!(
            failed.to_string(),
            format!(
                "Failed to parse fill report for fill-invalid: {}",
                parse_betfair_timestamp("invalid-date").unwrap_err(),
            )
        );
        assert_eq!(reports.len(), 1);
        assert_eq!(
            reports[0],
            FillReport::new(
                account_id,
                InstrumentId::from("1.100-12345.BETFAIR"),
                VenueOrderId::from("fill-bet"),
                TradeId::from("fill-bet-7.00"),
                OrderSide::Sell,
                Quantity::from("3.00"),
                Price::from("3.00"),
                Money::zero(currency),
                LiquiditySide::NoLiquiditySide,
                None,
                None,
                parse_betfair_timestamp("2026-08-25T00:00:00Z").unwrap(),
                UnixNanos::default(),
                Some(reports[0].report_id),
            )
        );
        assert!(repeated.is_empty());
    }

    #[rstest]
    fn test_reconciliation_resolves_unique_closed_replace_without_new_bet() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-RECOVERY-REPLACE-CANCELED");
        let strategy_id = StrategyId::from("S-001");
        let old_bet_id = "old-bet";
        let mut order = make_summary(
            old_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        order.size_remaining = Some(Decimal::ZERO);
        order.size_cancelled = Some(Decimal::from(10));
        let mut report =
            parse_current_order_report(&order, account_id, UnixNanos::default()).unwrap();
        report.client_order_id = Some(client_order_id);
        let mut reports = vec![report];
        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(old_bet_id));
        state.register_pending_replace(
            client_order_id,
            old_bet_id.to_string(),
            Some(Quantity::from(10)),
        );
        state.mark_pending_replace_ambiguous(client_order_id, old_bet_id);
        let (emitter, _receiver) = emitter_with_receiver(account_id);

        let updates = resolve_pending_modifies_in_state(
            &mut reports,
            &AHashMap::new(),
            &AHashMap::new(),
            &mut state,
            &emitter,
            None,
        );

        assert!(updates.is_empty());
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].client_order_id, Some(client_order_id));
        assert_eq!(reports[0].venue_order_id, VenueOrderId::from(old_bet_id));
        assert_eq!(reports[0].order_status, OrderStatus::Canceled);
        assert!(!state.pending_replace_awaits_reconciliation(&client_order_id, old_bet_id));
        assert!(state.is_retained_terminal_order(&client_order_id));
    }

    #[rstest]
    fn test_reconciliation_folds_replaced_leg_fills_into_successor() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-REPLACED-FILLS");
        let strategy_id = StrategyId::from("S-001");
        let old_bet_id = "old-bet";
        let new_bet_id = "new-bet";
        let mut old_order = make_summary(
            old_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        old_order.size_matched = Some(Decimal::from(4));
        old_order.size_remaining = Some(Decimal::ZERO);
        old_order.size_cancelled = Some(Decimal::from(6));
        old_order.average_price_matched = Some(Decimal::from(3));
        let mut old_report =
            parse_current_order_report(&old_order, account_id, UnixNanos::default()).unwrap();
        old_report.client_order_id = Some(client_order_id);
        let mut new_order = make_summary(
            new_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-08-25T00:01:00Z",
        );
        new_order.price_size.size = Decimal::from(6);
        new_order.size_matched = Some(Decimal::from(2));
        new_order.size_remaining = Some(Decimal::from(4));
        new_order.average_price_matched = Some(Decimal::from(5));
        let mut new_report =
            parse_current_order_report(&new_order, account_id, UnixNanos::default()).unwrap();
        new_report.client_order_id = Some(client_order_id);
        let mut reports = vec![old_report, new_report];
        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(new_bet_id));
        state
            .replaced_venue_order_ids
            .insert(old_bet_id.to_string());
        let (emitter, _receiver) = emitter_with_receiver(account_id);

        let updates = resolve_pending_modifies_in_state(
            &mut reports,
            &AHashMap::new(),
            &AHashMap::new(),
            &mut state,
            &emitter,
            None,
        );

        assert!(updates.is_empty());
        assert_eq!(reports.len(), 1);
        let successor = reports
            .iter()
            .find(|report| report.venue_order_id == VenueOrderId::from(new_bet_id))
            .unwrap();
        assert_eq!(successor.order_status, OrderStatus::PartiallyFilled);
        assert_eq!(successor.quantity, Quantity::from("10"));
        assert_eq!(successor.filled_qty, Quantity::from("6"));
        assert_eq!(successor.avg_px, Some(Decimal::from(22) / Decimal::from(6)));
    }

    #[rstest]
    fn test_reconciliation_fills_across_repeated_replacements() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-REPEATED-REPLACEMENTS");
        let strategy_id = StrategyId::from("S-001");
        let first_bet_id = "first-bet";
        let second_bet_id = "second-bet";
        let third_bet_id = "third-bet";
        let mut first_order = make_summary(
            first_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        first_order.size_matched = Some(Decimal::from(1));
        first_order.size_remaining = Some(Decimal::ZERO);
        first_order.size_cancelled = Some(Decimal::from(9));
        first_order.average_price_matched = Some(Decimal::from(2));
        let mut second_order = make_summary(
            second_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:01:00Z",
        );
        second_order.price_size.size = Decimal::from(9);
        second_order.size_matched = Some(Decimal::from(2));
        second_order.size_remaining = Some(Decimal::ZERO);
        second_order.size_cancelled = Some(Decimal::from(7));
        second_order.average_price_matched = Some(Decimal::from(3));
        let mut third_order = make_summary(
            third_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-08-25T00:02:00Z",
        );
        third_order.price_size.size = Decimal::from(7);
        third_order.size_matched = Some(Decimal::from(3));
        third_order.size_remaining = Some(Decimal::from(4));
        third_order.average_price_matched = Some(Decimal::from(4));
        let mut reports = Vec::new();

        for order in [&first_order, &second_order, &third_order] {
            let mut report =
                parse_current_order_report(order, account_id, UnixNanos::default()).unwrap();
            report.client_order_id = Some(client_order_id);
            reports.push(report);
        }

        let mut state = OcmState::default();
        state.restore_order(
            client_order_id,
            strategy_id,
            VenueOrderId::from(third_bet_id),
        );
        state
            .replaced_venue_order_ids
            .insert(first_bet_id.to_string());
        state
            .replaced_venue_order_ids
            .insert(second_bet_id.to_string());
        let (emitter, _receiver) = emitter_with_receiver(account_id);

        let updates = resolve_pending_modifies_in_state(
            &mut reports,
            &AHashMap::new(),
            &AHashMap::new(),
            &mut state,
            &emitter,
            None,
        );

        assert!(updates.is_empty());
        let successor = reports
            .iter()
            .find(|report| report.venue_order_id == VenueOrderId::from(third_bet_id))
            .unwrap();
        assert_eq!(successor.quantity, Quantity::from("10"));
        assert_eq!(successor.filled_qty, Quantity::from("6"));
        assert_eq!(successor.avg_px, Some(Decimal::from(20) / Decimal::from(6)));
    }

    #[rstest]
    fn test_reconciliation_folds_fills_into_terminal_successor() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-TERMINAL-SUCCESSOR");
        let strategy_id = StrategyId::from("S-001");
        let old_bet_id = "old-bet";
        let new_bet_id = "new-bet";
        let mut old_order = make_summary(
            old_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        old_order.size_matched = Some(Decimal::from(4));
        old_order.size_remaining = Some(Decimal::ZERO);
        old_order.size_cancelled = Some(Decimal::from(6));
        old_order.average_price_matched = Some(Decimal::from(3));
        let mut new_order = make_summary(
            new_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:01:00Z",
        );
        new_order.price_size.size = Decimal::from(6);
        new_order.size_matched = Some(Decimal::from(6));
        new_order.size_remaining = Some(Decimal::ZERO);
        new_order.average_price_matched = Some(Decimal::from(5));
        let mut reports = Vec::new();

        for order in [&old_order, &new_order] {
            let mut report =
                parse_current_order_report(order, account_id, UnixNanos::default()).unwrap();
            report.client_order_id = Some(client_order_id);
            reports.push(report);
        }

        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(new_bet_id));
        state
            .replaced_venue_order_ids
            .insert(old_bet_id.to_string());
        let (emitter, _receiver) = emitter_with_receiver(account_id);

        let updates = resolve_pending_modifies_in_state(
            &mut reports,
            &AHashMap::new(),
            &AHashMap::new(),
            &mut state,
            &emitter,
            None,
        );

        assert!(updates.is_empty());
        // The retained terminal identity keeps the predecessor leg in the mass
        // status; the engine short-circuits it as a superseded cancel.
        assert_eq!(reports.len(), 2);
        let successor = reports
            .iter()
            .find(|report| report.venue_order_id == VenueOrderId::from(new_bet_id))
            .unwrap();
        assert_eq!(successor.order_status, OrderStatus::Filled);
        assert_eq!(successor.quantity, Quantity::from("10"));
        assert_eq!(successor.filled_qty, Quantity::from("10"));
        assert_eq!(
            successor.avg_px,
            Some(Decimal::from(42) / Decimal::from(10))
        );
    }

    #[rstest]
    fn test_replace_fold_includes_replaced_leg_voided_quantity() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-REPLACE-VOIDED-LEG");
        let strategy_id = StrategyId::from("S-001");
        let old_bet_id = "old-bet";
        let new_bet_id = "new-bet";
        // Original size 10: 4 matched, 2 non-reopened voided, 4 still cancelled/unfilled
        let mut old_order = make_summary(
            old_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        old_order.size_matched = Some(Decimal::from(4));
        old_order.size_voided = Some(Decimal::from(2));
        old_order.size_remaining = Some(Decimal::ZERO);
        old_order.size_cancelled = Some(Decimal::from(4));
        // Betfair re-places the replacement bet for exactly the pre-replace remaining size
        // (10 - 4 matched - 2 voided = 4), not the original total.
        let mut new_order = make_summary(
            new_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-08-25T00:01:00Z",
        );
        new_order.price_size.size = Decimal::from(4);
        new_order.size_matched = Some(Decimal::ZERO);
        new_order.size_remaining = Some(Decimal::from(4));
        let mut reports = Vec::new();

        for order in [&old_order, &new_order] {
            let mut report =
                parse_current_order_report(order, account_id, UnixNanos::default()).unwrap();
            report.client_order_id = Some(client_order_id);
            reports.push(report);
        }

        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(new_bet_id));
        state
            .replaced_venue_order_ids
            .insert(old_bet_id.to_string());
        let (emitter, _receiver) = emitter_with_receiver(account_id);

        resolve_pending_modifies_in_state(
            &mut reports,
            &AHashMap::new(),
            &AHashMap::from([(old_bet_id.to_string(), Quantity::from(2))]),
            &mut state,
            &emitter,
            None,
        );

        let successor = reports
            .iter()
            .find(|report| report.venue_order_id == VenueOrderId::from(new_bet_id))
            .unwrap();
        // 4 (new leg's own placed size) + 4 (old leg matched) + 2 (old leg voided)
        assert_eq!(successor.quantity, Quantity::from("10"));
        assert_eq!(successor.filled_qty, Quantity::from("4"));
    }

    #[rstest]
    fn test_replace_fold_of_voided_only_leg_keeps_successor_accepted() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-REPLACE-VOIDED-ONLY-LEG");
        let strategy_id = StrategyId::from("S-001");
        let old_bet_id = "old-bet";
        let new_bet_id = "new-bet";
        let mut old_order = make_summary(
            old_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        old_order.size_matched = Some(Decimal::ZERO);
        old_order.size_voided = Some(Decimal::from(2));
        old_order.size_remaining = Some(Decimal::ZERO);
        old_order.size_cancelled = Some(Decimal::from(8));
        let mut new_order = make_summary(
            new_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-08-25T00:01:00Z",
        );
        new_order.price_size.size = Decimal::from(8);
        new_order.size_matched = Some(Decimal::ZERO);
        new_order.size_remaining = Some(Decimal::from(8));
        let mut reports = Vec::new();

        for order in [&old_order, &new_order] {
            let mut report =
                parse_current_order_report(order, account_id, UnixNanos::default()).unwrap();
            report.client_order_id = Some(client_order_id);
            reports.push(report);
        }

        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(new_bet_id));
        state
            .replaced_venue_order_ids
            .insert(old_bet_id.to_string());
        let (emitter, _receiver) = emitter_with_receiver(account_id);

        resolve_pending_modifies_in_state(
            &mut reports,
            &AHashMap::new(),
            &AHashMap::from([(old_bet_id.to_string(), Quantity::from(2))]),
            &mut state,
            &emitter,
            None,
        );

        let successor = reports
            .iter()
            .find(|report| report.venue_order_id == VenueOrderId::from(new_bet_id))
            .unwrap();
        assert_eq!(successor.order_status, OrderStatus::Accepted);
        assert_eq!(successor.quantity, Quantity::from("10"));
        assert_eq!(successor.filled_qty, Quantity::from("0"));
        assert_eq!(successor.avg_px, None);
    }

    #[rstest]
    fn test_reconciliation_promotion_folds_replaced_leg_voided_quantity() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-PROMOTED-VOIDED-LEG");
        let strategy_id = StrategyId::from("S-001");
        let old_bet_id = "old-bet";
        let new_bet_id = "new-bet";
        // Original size 10: the old bet matched 4 and had 2 voided before the replace
        let mut old_order = make_summary(
            old_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        old_order.size_matched = Some(Decimal::from(4));
        old_order.size_voided = Some(Decimal::from(2));
        old_order.size_remaining = Some(Decimal::ZERO);
        old_order.size_cancelled = Some(Decimal::from(4));
        let mut new_order = make_summary(
            new_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:01:00Z",
        );
        new_order.price_size.size = Decimal::from(4);
        new_order.size_matched = Some(Decimal::ZERO);
        new_order.size_remaining = Some(Decimal::ZERO);
        new_order.size_cancelled = Some(Decimal::from(4));
        let mut reports = Vec::new();

        for order in [&old_order, &new_order] {
            let mut report =
                parse_current_order_report(order, account_id, UnixNanos::default()).unwrap();
            report.client_order_id = Some(client_order_id);
            reports.push(report);
        }

        // The replace is still pending, so this pass is what marks the old bet replaced
        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(old_bet_id));
        state.register_pending_replace(
            client_order_id,
            old_bet_id.to_string(),
            Some(Quantity::from(10)),
        );
        let (emitter, _receiver) = emitter_with_receiver(account_id);

        let updates = resolve_pending_modifies_in_state(
            &mut reports,
            &AHashMap::new(),
            &AHashMap::from([(old_bet_id.to_string(), Quantity::from(2))]),
            &mut state,
            &emitter,
            None,
        );

        let [OrderEventAny::Updated(updated)] = updates.as_slice() else {
            panic!("expected one OrderUpdated, was {updates:?}");
        };

        assert_eq!(updated.venue_order_id, Some(VenueOrderId::from(new_bet_id)));
        assert_eq!(updated.quantity, Quantity::from("10"));
        assert!(state.replaced_venue_order_ids.contains(old_bet_id));
        let [successor] = reports.as_slice() else {
            panic!("expected the successor's report only, was {reports:?}");
        };

        // 4 (successor's own size) + 4 (old bet matched) + 2 (old bet voided)
        assert_eq!(successor.venue_order_id, VenueOrderId::from(new_bet_id));
        assert_eq!(successor.quantity, Quantity::from("10"));
        assert_eq!(successor.filled_qty, Quantity::from("4"));
        assert_eq!(successor.order_status, OrderStatus::Canceled);
    }

    #[rstest]
    #[case::executable_successor(
        BetfairOrderStatus::Executable,
        1,
        1,
        OrderStatus::PartiallyFilled
    )]
    #[case::closed_successor(BetfairOrderStatus::ExecutionComplete, 0, 2, OrderStatus::Canceled)]
    fn test_ambiguous_replace_resolution_keeps_replaced_leg_voided_fold(
        #[case] successor_status: BetfairOrderStatus,
        #[case] expected_rejections: usize,
        #[case] expected_reports: usize,
        #[case] expected_status: OrderStatus,
    ) {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-AMBIGUOUS-AFTER-VOIDED-LEG");
        let strategy_id = StrategyId::from("S-001");
        let old_bet_id = "old-bet";
        let new_bet_id = "new-bet";
        // Original size 10: the replaced leg matched 4 and had 2 voided
        let mut old_order = make_summary(
            old_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        old_order.size_matched = Some(Decimal::from(4));
        old_order.size_voided = Some(Decimal::from(2));
        old_order.size_remaining = Some(Decimal::ZERO);
        old_order.size_cancelled = Some(Decimal::from(4));
        let mut new_order = make_summary(
            new_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            successor_status,
            "2026-08-25T00:01:00Z",
        );
        new_order.price_size.size = Decimal::from(4);
        new_order.size_matched = Some(Decimal::ZERO);

        if successor_status == BetfairOrderStatus::Executable {
            new_order.size_remaining = Some(Decimal::from(4));
        } else {
            new_order.size_remaining = Some(Decimal::ZERO);
            new_order.size_cancelled = Some(Decimal::from(4));
        }

        let mut reports = Vec::new();

        for order in [&old_order, &new_order] {
            let mut report =
                parse_current_order_report(order, account_id, UnixNanos::default()).unwrap();
            report.client_order_id = Some(client_order_id);
            reports.push(report);
        }

        // A second replace of the successor went ambiguous, and no further bet is listed
        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(new_bet_id));
        state
            .replaced_venue_order_ids
            .insert(old_bet_id.to_string());
        state.register_pending_replace(
            client_order_id,
            new_bet_id.to_string(),
            Some(Quantity::from(10)),
        );
        state.mark_pending_replace_ambiguous(client_order_id, new_bet_id);
        let (emitter, _receiver) = emitter_with_receiver(account_id);

        let updates = resolve_pending_modifies_in_state(
            &mut reports,
            &AHashMap::new(),
            &AHashMap::from([(old_bet_id.to_string(), Quantity::from(2))]),
            &mut state,
            &emitter,
            None,
        );

        let rejections = updates
            .iter()
            .filter(|update| matches!(update, OrderEventAny::ModifyRejected(_)))
            .count();
        assert_eq!(updates.len(), expected_rejections);
        assert_eq!(rejections, expected_rejections);
        assert!(!state.pending_replace_awaits_reconciliation(&client_order_id, new_bet_id));
        assert_eq!(reports.len(), expected_reports);
        let successor = reports
            .iter()
            .find(|report| report.venue_order_id == VenueOrderId::from(new_bet_id))
            .unwrap();
        // 4 (successor's own size) + 4 (replaced leg matched) + 2 (replaced leg voided)
        assert_eq!(successor.quantity, Quantity::from("10"));
        assert_eq!(successor.filled_qty, Quantity::from("4"));
        assert_eq!(successor.order_status, expected_status);
    }

    #[rstest]
    fn test_reconciliation_reduction_includes_replaced_leg_voided_quantity() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-REDUCED-VOIDED-REPLACEMENT");
        let strategy_id = StrategyId::from("S-001");
        let old_bet_id = "old-bet";
        let new_bet_id = "new-bet";
        let mut old_order = make_summary(
            old_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        old_order.size_matched = Some(Decimal::from(4));
        old_order.size_remaining = Some(Decimal::ZERO);
        old_order.size_voided = Some(Decimal::from(2));
        old_order.size_cancelled = Some(Decimal::from(4));
        let mut new_order = make_summary(
            new_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-08-25T00:01:00Z",
        );
        new_order.price_size.size = Decimal::from(4);
        new_order.size_matched = Some(Decimal::ZERO);
        new_order.size_remaining = Some(Decimal::from(4));
        let mut reports = Vec::new();

        for order in [&old_order, &new_order] {
            let mut report =
                parse_current_order_report(order, account_id, UnixNanos::default()).unwrap();
            report.client_order_id = Some(client_order_id);
            reports.push(report);
        }

        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(new_bet_id));
        state
            .replaced_venue_order_ids
            .insert(old_bet_id.to_string());
        // original(11) sits just above the computed active quantity (10 = 4 new-leg active + 4
        // old-leg matched + 2 old-leg voided), clearing the `< original` confirmation boundary
        // without the wide, order-data-disconnected margin a much larger original would give.
        state.register_pending_reduction(
            client_order_id,
            new_bet_id.to_string(),
            Quantity::from(11),
            Quantity::from(8),
        );

        let (emitter, _receiver) = emitter_with_receiver(account_id);

        let updates = resolve_pending_modifies_in_state(
            &mut reports,
            &AHashMap::from([(new_bet_id.to_string(), Quantity::from(4))]),
            &AHashMap::from([(old_bet_id.to_string(), Quantity::from(2))]),
            &mut state,
            &emitter,
            None,
        );

        // 4 (new leg's own active) + 4 (old leg's matched) + 2 (old leg's voided) = 10, not the
        // 8 it would be without the replaced-leg voided quantity.
        assert_eq!(state.reduced_quantity(new_bet_id), Some(Quantity::from(10)));
        assert_eq!(updates.len(), 1);

        let OrderEventAny::Updated(updated) = &updates[0] else {
            panic!("expected reduction update");
        };
        assert_eq!(updated.quantity, Quantity::from(10));
        assert_eq!(updated.client_order_id, client_order_id);
        assert_eq!(updated.venue_order_id, Some(VenueOrderId::from(new_bet_id)));
    }

    #[rstest]
    #[case::confirmed(true)]
    #[case::pending(false)]
    fn test_reconciliation_preserves_confirmed_reduction_across_replacement(
        #[case] confirmed: bool,
    ) {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-REDUCED-REPLACEMENT");
        let strategy_id = StrategyId::from("S-001");
        let old_bet_id = "old-bet";
        let new_bet_id = "new-bet";
        let mut old_order = make_summary(
            old_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        old_order.size_matched = Some(Decimal::from(4));
        old_order.size_remaining = Some(Decimal::ZERO);
        old_order.size_cancelled = Some(Decimal::from(6));
        old_order.average_price_matched = Some(Decimal::from(3));
        let mut new_order = make_summary(
            new_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-08-25T00:01:00Z",
        );
        new_order.price_size.size = Decimal::from(4);
        new_order.size_matched = Some(Decimal::ZERO);
        new_order.size_remaining = Some(Decimal::from(4));
        let mut reports = Vec::new();

        for order in [&old_order, &new_order] {
            let mut report =
                parse_current_order_report(order, account_id, UnixNanos::default()).unwrap();
            report.client_order_id = Some(client_order_id);
            reports.push(report);
        }

        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(new_bet_id));
        state
            .replaced_venue_order_ids
            .insert(old_bet_id.to_string());
        state.register_pending_reduction(
            client_order_id,
            new_bet_id.to_string(),
            Quantity::from(10),
            Quantity::from(8),
        );

        if confirmed {
            assert!(state.complete_pending_reduction(
                &client_order_id,
                new_bet_id,
                Quantity::from(8)
            ));
        }

        let (emitter, _receiver) = emitter_with_receiver(account_id);

        let updates = resolve_pending_modifies_in_state(
            &mut reports,
            &AHashMap::from([(new_bet_id.to_string(), Quantity::from(4))]),
            &AHashMap::new(),
            &mut state,
            &emitter,
            None,
        );

        assert_eq!(state.reduced_quantity(new_bet_id), Some(Quantity::from(8)));

        if !confirmed {
            assert_eq!(updates.len(), 1);

            let OrderEventAny::Updated(updated) = &updates[0] else {
                panic!("expected reduction update");
            };

            assert_eq!(updated.quantity, Quantity::from(8));
            assert_eq!(updated.client_order_id, client_order_id);
            assert_eq!(updated.venue_order_id, Some(VenueOrderId::from(new_bet_id)));
            return;
        }

        assert!(updates.is_empty());
        let successor = reports
            .iter()
            .find(|report| report.venue_order_id == VenueOrderId::from(new_bet_id))
            .unwrap();
        assert_eq!(successor.quantity, Quantity::from("8"));
        assert_eq!(successor.filled_qty, Quantity::from("4"));
        assert_eq!(successor.avg_px, Some(Decimal::from(3)));
    }

    #[rstest]
    #[case::confirmed(3, Some(8))]
    #[case::racing_fill(4, Some(9))]
    #[case::unchanged(5, None)]
    fn test_stream_reduction_after_replacement(#[case] active: i64, #[case] expected: Option<i64>) {
        let client_order_id = ClientOrderId::from("O-1");
        let strategy_id = StrategyId::from("S-001");
        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from("old-bet"));
        state.register_pending_replace(
            client_order_id,
            "old-bet".to_string(),
            Some(Quantity::from(10)),
        );
        state
            .complete_pending_replace(client_order_id, "old-bet", VenueOrderId::from("new-bet"))
            .unwrap();
        state
            .fill_tracker
            .sync_order("old-bet", Decimal::from(5), Decimal::from(3));
        state.fill_tracker.sync_voided_qty("old-bet", Decimal::ONE);
        state.register_pending_reduction(
            client_order_id,
            "new-bet".to_string(),
            Quantity::from(10),
            Quantity::from(8),
        );
        let fixture: serde_json::Value =
            serde_json::from_str(&load_test_json("stream/ocm_harness_partial_fill.json")).unwrap();
        let mut order: UnmatchedOrder =
            serde_json::from_value(fixture["oc"][0]["orc"][0]["uo"][0].clone()).unwrap();
        order.id = "new-bet".to_string();
        order.sm = Some(Decimal::ZERO);
        order.sr = Some(Decimal::from(active));

        let result = BetfairExecutionClient::resolve_pending_reduction_from_stream(
            &mut state,
            Some((client_order_id, strategy_id)),
            &order,
        );
        let repeated = BetfairExecutionClient::resolve_pending_reduction_from_stream(
            &mut state,
            Some((client_order_id, strategy_id)),
            &order,
        );

        let expected_quantity =
            expected.map(|quantity| parse_betfair_quantity(Decimal::from(quantity)).unwrap());
        assert_eq!(
            result,
            expected_quantity.map(|quantity| (client_order_id, strategy_id, quantity))
        );
        assert_eq!(state.reduced_quantity("new-bet"), expected_quantity);
        assert_eq!(repeated, None);
    }

    #[rstest]
    fn test_query_replaced_leg_folds_skip_ambiguous_owner() {
        let suffix = "12345678901234567890123456789012";
        let first = ClientOrderId::from(format!("FIRST-{suffix}"));
        let second = ClientOrderId::from(format!("SECOND-{suffix}"));
        let mut state = OcmState::default();
        state.restore_order(
            first,
            StrategyId::from("S-FIRST"),
            VenueOrderId::from("old-bet"),
        );
        state.restore_order(
            second,
            StrategyId::from("S-SECOND"),
            VenueOrderId::from("new-bet"),
        );
        state.replaced_venue_order_ids.insert("old-bet".to_string());
        let mut old_order = make_summary(
            "old-bet",
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        old_order.size_matched = Some(Decimal::from(4));
        old_order.size_remaining = Some(Decimal::ZERO);
        old_order.size_cancelled = Some(Decimal::from(6));
        old_order.customer_order_ref = Some(suffix.to_string());
        let mut new_order = make_summary(
            "new-bet",
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-08-25T00:01:00Z",
        );
        new_order.size_remaining = Some(Decimal::from(4));
        new_order.customer_order_ref = Some(suffix.to_string());
        let candidates = vec![old_order, new_order];

        let fills = replaced_leg_fills_from_candidates(&candidates, &candidates[1], &state);

        assert!(fills.matched.is_zero());
    }

    #[rstest]
    fn test_replaced_leg_fills_unknown_average_degrades_to_none() {
        let account_id = AccountId::from("BETFAIR-001");
        let mut successor_order = make_summary(
            "new-bet",
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-08-25T00:01:00Z",
        );
        successor_order.price_size.size = Decimal::from(2);
        successor_order.size_matched = Some(Decimal::from(2));
        successor_order.size_remaining = Some(Decimal::ZERO);
        successor_order.average_price_matched = Some(Decimal::from(5));
        let mut report =
            parse_current_order_report(&successor_order, account_id, UnixNanos::default()).unwrap();

        let mut fills = ReplacedLegFills::default();
        fills.accumulate(Quantity::from("4"), None);
        fills.fold(&mut report, false);

        assert_eq!(report.quantity, Quantity::from("6"));
        assert_eq!(report.filled_qty, Quantity::from("6"));
        assert_eq!(report.avg_px, None);
    }

    #[rstest]
    fn test_query_replaced_leg_folds_keep_confirmed_reduction_quantity() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-QUERY-REDUCED-REPLACEMENT");
        let strategy_id = StrategyId::from("S-001");
        let old_bet_id = "old-bet";
        let new_bet_id = "new-bet";
        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(new_bet_id));
        state
            .replaced_venue_order_ids
            .insert(old_bet_id.to_string());
        state.register_pending_reduction(
            client_order_id,
            new_bet_id.to_string(),
            Quantity::from(10),
            Quantity::from(8),
        );
        assert!(state.complete_pending_reduction(&client_order_id, new_bet_id, Quantity::from(8)));

        let mut old_order = make_summary(
            old_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        old_order.size_matched = Some(Decimal::from(4));
        old_order.size_remaining = Some(Decimal::ZERO);
        old_order.size_cancelled = Some(Decimal::from(6));
        old_order.average_price_matched = Some(Decimal::from(3));
        old_order.customer_order_ref = Some(make_customer_order_ref(client_order_id.as_str()));
        // The venue can keep the successor's original placed size after a reduction.
        let mut new_order = make_summary(
            new_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-08-25T00:01:00Z",
        );
        new_order.price_size.size = Decimal::from(6);
        new_order.size_remaining = Some(Decimal::from(4));
        new_order.customer_order_ref = Some(make_customer_order_ref(client_order_id.as_str()));
        let candidates = vec![old_order, new_order.clone()];
        let mut report =
            parse_current_order_report(&new_order, account_id, UnixNanos::default()).unwrap();

        let fills = replaced_leg_fills_from_candidates(&candidates, &candidates[1], &state);
        assert!(!fills.matched.is_zero());
        let reduced_quantity = state.reduced_quantity(&new_order.bet_id);

        if !fills.matched.is_zero()
            && let Some(quantity) = reduced_quantity
        {
            report.quantity = quantity;
        }

        fills.fold(&mut report, reduced_quantity.is_some());

        assert_eq!(report.quantity, Quantity::from("8"));
        assert_eq!(report.filled_qty, Quantity::from("4"));
        assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
    }

    #[rstest]
    fn test_query_replaced_leg_folds_include_voided_quantity() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-QUERY-VOIDED-REPLACEMENT");
        let strategy_id = StrategyId::from("S-001");
        let old_bet_id = "old-bet";
        let new_bet_id = "new-bet";
        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(new_bet_id));
        state
            .replaced_venue_order_ids
            .insert(old_bet_id.to_string());

        // Original size 10: the replaced leg matched 4 and had 2 voided
        let mut old_order = make_summary(
            old_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        old_order.size_matched = Some(Decimal::from(4));
        old_order.size_voided = Some(Decimal::from(2));
        old_order.size_remaining = Some(Decimal::ZERO);
        old_order.size_cancelled = Some(Decimal::from(4));
        old_order.customer_order_ref = Some(make_customer_order_ref(client_order_id.as_str()));
        let mut new_order = make_summary(
            new_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-08-25T00:01:00Z",
        );
        new_order.price_size.size = Decimal::from(4);
        new_order.size_remaining = Some(Decimal::from(4));
        new_order.customer_order_ref = Some(make_customer_order_ref(client_order_id.as_str()));
        let candidates = vec![old_order, new_order.clone()];
        let mut report =
            parse_current_order_report(&new_order, account_id, UnixNanos::default()).unwrap();

        let fills = replaced_leg_fills_from_candidates(&candidates, &candidates[1], &state);
        assert_eq!(fills.matched, Quantity::from("4"));
        assert_eq!(fills.voided, Quantity::from("2"));

        fills.fold(&mut report, false);

        assert_eq!(report.quantity, Quantity::from("10"));
        assert_eq!(report.filled_qty, Quantity::from("4"));
        assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
    }

    #[rstest]
    fn test_replaced_leg_fills_promote_accepted_to_partially_filled() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-RECOVERY-PRIOR-FILLS");
        let strategy_id = StrategyId::from("S-001");
        let old_bet_id = "old-bet";
        let new_bet_id = "new-bet";
        let mut old_order = make_summary(
            old_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        old_order.size_matched = Some(Decimal::from(4));
        old_order.size_remaining = Some(Decimal::ZERO);
        old_order.size_cancelled = Some(Decimal::from(6));
        old_order.average_price_matched = Some(Decimal::from(3));
        let mut new_order = make_summary(
            new_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-08-25T00:01:00Z",
        );
        new_order.price_size.size = Decimal::from(6);
        new_order.size_matched = Some(Decimal::ZERO);
        new_order.size_remaining = Some(Decimal::from(6));
        let mut reports = Vec::new();

        for order in [&old_order, &new_order] {
            let mut report =
                parse_current_order_report(order, account_id, UnixNanos::default()).unwrap();
            report.client_order_id = Some(client_order_id);
            reports.push(report);
        }

        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(new_bet_id));
        state
            .replaced_venue_order_ids
            .insert(old_bet_id.to_string());
        let (emitter, _receiver) = emitter_with_receiver(account_id);

        let updates = resolve_pending_modifies_in_state(
            &mut reports,
            &AHashMap::new(),
            &AHashMap::new(),
            &mut state,
            &emitter,
            None,
        );

        assert!(updates.is_empty());
        let successor = reports
            .iter()
            .find(|report| report.venue_order_id == VenueOrderId::from(new_bet_id))
            .unwrap();
        assert_eq!(successor.order_status, OrderStatus::PartiallyFilled);
        assert_eq!(successor.quantity, Quantity::from("10"));
        assert_eq!(successor.filled_qty, Quantity::from("4"));
        assert_eq!(successor.avg_px, Some(Decimal::from(3)));
    }

    #[rstest]
    fn test_reconciliation_promotes_replace_folding_prior_fills() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-PROMOTED-REPLACE-FILLS");
        let strategy_id = StrategyId::from("S-001");
        let old_bet_id = "old-bet";
        let new_bet_id = "new-bet";
        let mut old_order = make_summary(
            old_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        old_order.size_matched = Some(Decimal::from(4));
        old_order.size_remaining = Some(Decimal::ZERO);
        old_order.size_cancelled = Some(Decimal::from(6));
        old_order.average_price_matched = Some(Decimal::from(3));
        let mut new_order = make_summary(
            new_bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:01:00Z",
        );
        new_order.price_size.size = Decimal::from(6);
        new_order.size_matched = Some(Decimal::from(6));
        new_order.size_remaining = Some(Decimal::ZERO);
        new_order.average_price_matched = Some(Decimal::from(5));
        let mut reports = Vec::new();

        for order in [&old_order, &new_order] {
            let mut report =
                parse_current_order_report(order, account_id, UnixNanos::default()).unwrap();
            report.client_order_id = Some(client_order_id);
            reports.push(report);
        }

        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(old_bet_id));
        state.register_pending_replace(
            client_order_id,
            old_bet_id.to_string(),
            Some(Quantity::from(10)),
        );
        let (emitter, _receiver) = emitter_with_receiver(account_id);

        let updates = resolve_pending_modifies_in_state(
            &mut reports,
            &AHashMap::new(),
            &AHashMap::new(),
            &mut state,
            &emitter,
            None,
        );

        assert_eq!(updates.len(), 1);

        match updates.into_iter().next().unwrap() {
            OrderEventAny::Updated(updated) => {
                assert_eq!(updated.client_order_id, client_order_id);
                assert_eq!(updated.venue_order_id, Some(VenueOrderId::from(new_bet_id)));
                assert_eq!(updated.quantity, Quantity::from("10"));
                assert!(updated.reconciliation);
            }
            other => panic!("expected replacement update, was {other:?}"),
        }

        assert_eq!(reports.len(), 1);
        let successor = &reports[0];
        assert_eq!(successor.venue_order_id, VenueOrderId::from(new_bet_id));
        assert_eq!(successor.order_status, OrderStatus::Filled);
        assert_eq!(successor.quantity, Quantity::from("10"));
        assert_eq!(successor.filled_qty, Quantity::from("10"));
        assert_eq!(
            successor.avg_px,
            Some(Decimal::from(42) / Decimal::from(10))
        );
    }

    #[rstest]
    fn test_reconciliation_keeps_terminal_report_after_reduction_confirmation() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-RECOVERY-REDUCTION-CLOSED");
        let strategy_id = StrategyId::from("S-001");
        let bet_id = "reduced-bet";
        let mut order = make_summary(
            bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        order.size_matched = Some(Decimal::from(4));
        order.size_remaining = Some(Decimal::ZERO);
        order.size_cancelled = Some(Decimal::from(6));
        order.average_price_matched = Some(Decimal::from(2));
        let mut report =
            parse_current_order_report(&order, account_id, UnixNanos::default()).unwrap();
        report.client_order_id = Some(client_order_id);
        let mut reports = vec![report];
        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(bet_id));
        state.register_pending_reduction(
            client_order_id,
            bet_id.to_string(),
            Quantity::from(10),
            Quantity::from(4),
        );
        let active_quantities = AHashMap::from([(bet_id.to_string(), Quantity::from(4))]);
        let (emitter, _receiver) = emitter_with_receiver(account_id);

        let updates = resolve_pending_modifies_in_state(
            &mut reports,
            &active_quantities,
            &AHashMap::new(),
            &mut state,
            &emitter,
            None,
        );

        assert!(updates.is_empty());
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].client_order_id, Some(client_order_id));
        assert_eq!(reports[0].venue_order_id, VenueOrderId::from(bet_id));
        assert_eq!(reports[0].order_status, OrderStatus::Canceled);
        assert_eq!(reports[0].quantity, Quantity::from(4));
        assert_eq!(state.reduced_quantity(bet_id), Some(Quantity::from(4)));
        assert!(state.is_retained_terminal_order(&client_order_id));
    }

    #[rstest]
    fn test_terminal_reconciliation_discards_non_actionable_reduction() {
        let account_id = AccountId::from("BETFAIR-001");
        let client_order_id = ClientOrderId::from("O-RECOVERY-REDUCTION-LAPSED");
        let strategy_id = StrategyId::from("S-001");
        let bet_id = "lapsed-bet";
        let mut order = make_summary(
            bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        order.size_matched = Some(Decimal::from(2));
        order.size_remaining = Some(Decimal::ZERO);
        order.size_cancelled = Some(Decimal::from(8));
        order.average_price_matched = Some(Decimal::from(2));
        let mut report =
            parse_current_order_report(&order, account_id, UnixNanos::default()).unwrap();
        report.client_order_id = Some(client_order_id);
        let mut reports = vec![report];
        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, VenueOrderId::from(bet_id));
        state.register_pending_reduction(
            client_order_id,
            bet_id.to_string(),
            Quantity::from(10),
            Quantity::from(4),
        );
        let active_quantities = AHashMap::from([(bet_id.to_string(), Quantity::from(2))]);
        let (emitter, _receiver) = emitter_with_receiver(account_id);

        let updates = resolve_pending_modifies_in_state(
            &mut reports,
            &active_quantities,
            &AHashMap::new(),
            &mut state,
            &emitter,
            None,
        );
        let late_rest =
            state.complete_pending_reduction(&client_order_id, bet_id, Quantity::from(4));

        assert!(updates.is_empty());
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].client_order_id, Some(client_order_id));
        assert_eq!(reports[0].venue_order_id, VenueOrderId::from(bet_id));
        assert_eq!(reports[0].order_status, OrderStatus::Canceled);
        assert_eq!(reports[0].quantity, Quantity::from(10));
        assert_eq!(state.reduced_quantity(bet_id), None);
        assert!(state.is_retained_terminal_order(&client_order_id));
        assert!(!late_rest);
    }

    #[rstest]
    fn test_reconciliation_gate_stale_commit_does_not_publish() {
        let gate = ReconciliationGate::default();
        let stale = gate.halt();
        let current = gate.halt();
        let published = AtomicBool::new(false);

        let committed = gate
            .commit(stale, || {
                published.store(true, Ordering::Release);
                Ok(())
            })
            .unwrap();

        assert!(!committed);
        assert!(!published.load(Ordering::Acquire));
        assert_eq!(gate.current_generation(), current);
    }

    #[rstest]
    fn test_ocm_state_persists_across_reconnections() {
        let ocm_state = Arc::new(Mutex::new(OcmState::default()));

        // Populate state before "reconnect"
        {
            let mut state = ocm_state.lock();
            let orders = vec![
                OrderSyncEntry {
                    bet_id: "bet1".to_string(),
                    venue_order_ids: vec!["bet1".to_string()],
                    client_order_id: ClientOrderId::from("O-001"),
                    strategy_id: StrategyId::from("S-001"),
                    filled_qty: Decimal::new(10, 0),
                    avg_px: Decimal::new(25, 1),
                    is_closed: false,
                    trade_ids: Vec::new(),
                },
                OrderSyncEntry {
                    bet_id: "bet2".to_string(),
                    venue_order_ids: vec!["bet2".to_string()],
                    client_order_id: ClientOrderId::from("O-002"),
                    strategy_id: StrategyId::from("S-001"),
                    filled_qty: Decimal::ZERO,
                    avg_px: Decimal::ZERO,
                    is_closed: true,
                    trade_ids: Vec::new(),
                },
            ];
            state.sync_from_orders(&orders);
        }

        // Verify state survives (simulates reconnection where Arc<Mutex<OcmState>> persists)
        let state = ocm_state.lock();
        let rfo = make_customer_order_ref("O-001");
        assert_eq!(
            state.resolve_client_order_id(Some(&rfo)),
            Some(ClientOrderId::from("O-001")),
        );
        assert!(state.terminal_orders.contains("bet2"));
        assert!(!state.terminal_orders.contains("bet1"));
    }

    #[rstest]
    fn test_ocm_state_sync_from_orders_populates_fill_tracker() {
        let mut state = OcmState::default();

        let orders = vec![OrderSyncEntry {
            bet_id: "bet_fill".to_string(),
            venue_order_ids: vec!["bet_fill".to_string()],
            client_order_id: ClientOrderId::from("O-FILL-001"),
            strategy_id: StrategyId::from("S-001"),
            filled_qty: Decimal::new(15, 0),
            avg_px: Decimal::new(30, 1),
            is_closed: false,
            trade_ids: Vec::new(),
        }];

        state.sync_from_orders(&orders);

        // Fill tracker should be pre-populated so that a stream update with
        // sm=15 does NOT produce a duplicate fill
        let uo = crate::stream::messages::UnmatchedOrder {
            id: "bet_fill".to_string(),
            p: Decimal::new(30, 1),
            s: Decimal::new(20, 0),
            side: crate::common::enums::StreamingSide::Back,
            status: crate::common::enums::StreamingOrderStatus::Executable,
            pt: Some(crate::common::enums::StreamingPersistenceType::Lapse),
            ot: crate::common::enums::StreamingOrderType::Limit,
            pd: 1_617_863_365_000,
            bsp: None,
            rfo: Some("O-FILL-001".to_string()),
            rfs: None,
            rc: None,
            rac: None,
            md: None,
            cd: None,
            ld: None,
            avp: Some(Decimal::new(30, 1)),
            sm: Some(Decimal::new(15, 0)),
            sr: None,
            sl: None,
            sc: None,
            sv: None,
            lsrc: None,
        };

        let instrument_id = InstrumentId::from("1.234567-12345-0.0.BETFAIR");
        let result = state.fill_tracker.maybe_fill_report(
            &uo,
            uo.s,
            instrument_id,
            AccountId::from("BETFAIR-001"),
            Currency::from("GBP"),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        assert!(
            result.is_none(),
            "synced fill should prevent duplicate fill report"
        );
    }

    #[rstest]
    fn test_terminal_stream_state_prevents_rest_fill_replay() {
        let data = load_test_json("rest/list_current_orders_execution_complete.json");
        let response: CurrentOrderSummaryReport = parse_jsonrpc(&data);
        let mut state = OcmState::default();
        let account_id = AccountId::from("BETFAIR-001");
        let currency = Currency::GBP();

        let mut stream_fill_count = 0;

        for order in &response.current_orders {
            let size_matched = order.size_matched.unwrap_or(Decimal::ZERO);

            if state
                .fill_tracker
                .advance_cumulative_fill(
                    &order.bet_id,
                    size_matched,
                    order.average_price_matched,
                    order.price_size.price,
                )
                .is_some()
            {
                stream_fill_count += 1;
            }
            state.mark_terminal_order(order.bet_id.clone());
        }

        let replay = build_incremental_fill_reports(
            &response.current_orders,
            &mut state.fill_tracker,
            account_id,
            currency,
            UnixNanos::default(),
        )
        .unwrap();

        assert_eq!(stream_fill_count, 2);
        assert!(replay.is_empty());
    }

    #[rstest]
    fn test_terminal_marker_without_fill_state_allows_rest_recovery() {
        let data = load_test_json("rest/list_current_orders_execution_complete.json");
        let response: CurrentOrderSummaryReport = parse_jsonrpc(&data);
        let mut state = OcmState::default();
        for order in &response.current_orders {
            state.mark_terminal_order(order.bet_id.clone());
        }

        let reports = build_incremental_fill_reports(
            &response.current_orders,
            &mut state.fill_tracker,
            AccountId::from("BETFAIR-001"),
            Currency::GBP(),
            UnixNanos::default(),
        )
        .unwrap();

        assert!(!reports.is_empty());
    }

    #[rstest]
    fn test_match_time_recovery_keeps_fill_for_order_placed_before_lookback() {
        let mut order = make_summary(
            "bet_pre_lookback",
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2020-01-01T00:00:00Z",
        );
        order.matched_date = Some("2026-08-24T00:00:00Z".to_string());
        order.size_matched = Some(Decimal::new(10, 0));
        order.size_remaining = Some(Decimal::ZERO);
        order.average_price_matched = Some(Decimal::new(25, 1));
        let mut fill_tracker = FillTracker::default();

        let reports = build_incremental_fill_reports(
            &[order],
            &mut fill_tracker,
            AccountId::from("BETFAIR-001"),
            Currency::GBP(),
            UnixNanos::default(),
        )
        .unwrap();

        assert_eq!(reports.len(), 1);
        assert_eq!(
            reports[0].venue_order_id,
            VenueOrderId::from("bet_pre_lookback")
        );
        assert_eq!(reports[0].last_qty, Quantity::from("10.00"));
    }

    #[rstest]
    fn test_rest_fill_omits_ambiguous_customer_order_ref() {
        let reference = "12345678901234567890123456789012";
        let first = ClientOrderId::from(format!("FIRST-{reference}"));
        let second = ClientOrderId::from(format!("SECOND-{reference}"));
        let strategy_id = StrategyId::from("S-001");
        let mut state = OcmState::default();
        state.restore_order(first, strategy_id, VenueOrderId::from("bet-first"));
        state.restore_order(second, strategy_id, VenueOrderId::from("bet-second"));

        let mut order = make_summary(
            "bet-ambiguous",
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        order.customer_order_ref = Some(reference.to_string());
        order.size_matched = Some(Decimal::new(10, 0));
        order.size_remaining = Some(Decimal::ZERO);
        order.average_price_matched = Some(Decimal::new(25, 1));
        let ocm_state = Arc::new(Mutex::new(state));

        let reports = finish_fill_reports(
            &[order],
            &ocm_state,
            AccountId::from("BETFAIR-001"),
            Currency::GBP(),
            UnixNanos::default(),
        )
        .unwrap();

        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].client_order_id, None);
        assert_eq!(
            reports[0].venue_order_id,
            VenueOrderId::from("bet-ambiguous"),
        );
    }

    #[rstest]
    #[case::unrecognized(false)]
    #[case::conflicting(true)]
    fn test_rest_fill_uses_known_bet_id_for_former_reference(#[case] conflicting: bool) {
        let reference = "12345678901234567890123456789012";
        let client_order_id = ClientOrderId::from(format!("{reference}-RESTORED"));
        let venue_order_id = VenueOrderId::from("bet-restored");
        let strategy_id = StrategyId::from("S-001");
        let mut state = OcmState::default();
        state.restore_order(client_order_id, strategy_id, venue_order_id);

        if conflicting {
            let fresh = ClientOrderId::from(format!("FRESH-{reference}"));
            state.register_submission(fresh, strategy_id).unwrap();
        }

        let mut order = make_summary(
            venue_order_id.as_str(),
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-08-25T00:00:00Z",
        );
        order.customer_order_ref = Some(reference.to_string());
        order.size_matched = Some(Decimal::from(10));
        order.average_price_matched = Some(Decimal::new(25, 1));
        let ocm_state = Arc::new(Mutex::new(state));

        let reports = finish_fill_reports(
            &[order],
            &ocm_state,
            AccountId::from("BETFAIR-001"),
            Currency::GBP(),
            UnixNanos::default(),
        )
        .unwrap();

        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].client_order_id, Some(client_order_id));
        assert_eq!(reports[0].venue_order_id, venue_order_id);
    }

    #[rstest]
    fn test_first_seen_rest_void_does_not_suppress_later_matched_quantity() {
        let mut order = make_summary(
            "bet_void_then_fill",
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-04-18T10:00:00Z",
        );
        order.price_size.size = Decimal::new(60, 0);
        order.size_matched = Some(Decimal::ZERO);
        order.size_remaining = Some(Decimal::ZERO);
        order.size_voided = Some(Decimal::new(50, 0));
        let mut state = OcmState::default();
        let account_id = AccountId::from("BETFAIR-001");

        let first = build_incremental_fill_reports(
            &[order.clone()],
            &mut state.fill_tracker,
            account_id,
            Currency::GBP(),
            UnixNanos::default(),
        )
        .unwrap();
        order.size_matched = Some(Decimal::new(10, 0));
        order.average_price_matched = Some(Decimal::new(25, 1));
        let later = build_incremental_fill_reports(
            &[order],
            &mut state.fill_tracker,
            account_id,
            Currency::GBP(),
            UnixNanos::default(),
        )
        .unwrap();

        assert!(first.is_empty());
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].last_qty, Quantity::from("10.00"));
        assert_eq!(later[0].last_px.as_decimal(), Decimal::new(25, 1));
    }

    #[rstest]
    fn test_fill_report_does_not_commit_price_restatement() {
        let mut order = make_summary(
            "bet-report-restate",
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-04-18T10:00:00Z",
        );
        order.price_size.size = Decimal::from(2);
        order.size_matched = Some(Decimal::from(2));
        order.size_remaining = Some(Decimal::ZERO);
        order.average_price_matched = Some(Decimal::from(12));
        let mut state = OcmState::default();
        let account_id = AccountId::from("BETFAIR-001");
        let first = build_incremental_fill_reports(
            &[order.clone()],
            &mut state.fill_tracker,
            account_id,
            Currency::GBP(),
            UnixNanos::default(),
        )
        .unwrap();
        order.average_price_matched = Some(Decimal::new(947, 2));
        let restated = build_incremental_fill_reports(
            &[order],
            &mut state.fill_tracker,
            account_id,
            Currency::GBP(),
            UnixNanos::default(),
        )
        .unwrap();
        let stream = state.fill_tracker.advance_cumulative_fill(
            "bet-report-restate",
            Decimal::from(2),
            Some(Decimal::new(947, 2)),
            Decimal::from(12),
        );

        assert_eq!(first.len(), 1);
        assert!(restated.is_empty());
        assert_eq!(stream.unwrap().2.as_decimal(), Decimal::new(947, 2));
    }

    #[rstest]
    fn test_rest_void_with_applied_fill_lots_remains_unseen_until_applied() {
        let bet_id = "bet_rest_void_pending";
        let mut state = OcmState::default();
        let initial = state.fill_tracker.advance_cumulative_fill(
            bet_id,
            Decimal::new(50, 0),
            Some(Decimal::new(20, 1)),
            Decimal::new(20, 1),
        );
        let mut order = make_summary(
            bet_id,
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-04-18T10:00:00Z",
        );
        order.price_size.size = Decimal::new(70, 0);
        order.size_matched = Some(Decimal::new(50, 0));
        order.size_remaining = Some(Decimal::ZERO);
        order.size_voided = Some(Decimal::new(20, 0));
        order.average_price_matched = Some(Decimal::new(20, 1));

        let reports = build_incremental_fill_reports(
            &[order],
            &mut state.fill_tracker,
            AccountId::from("BETFAIR-001"),
            Currency::GBP(),
            UnixNanos::default(),
        )
        .unwrap();
        let update = crate::stream::messages::UnmatchedOrder {
            id: bet_id.to_string(),
            p: Decimal::new(20, 1),
            s: Decimal::new(70, 0),
            side: crate::common::enums::StreamingSide::Back,
            status: crate::common::enums::StreamingOrderStatus::ExecutionComplete,
            pt: Some(crate::common::enums::StreamingPersistenceType::Lapse),
            ot: crate::common::enums::StreamingOrderType::Limit,
            pd: 1_617_863_365_000,
            bsp: None,
            rfo: None,
            rfs: None,
            rc: None,
            rac: None,
            md: None,
            cd: None,
            ld: None,
            avp: Some(Decimal::new(20, 1)),
            sm: Some(Decimal::new(50, 0)),
            sr: Some(Decimal::ZERO),
            sl: None,
            sc: None,
            sv: Some(Decimal::new(20, 0)),
            lsrc: None,
        };

        assert!(initial.is_some());
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].last_qty, Quantity::from("20.00"));
        assert!(state.fill_tracker.has_unseen_fill_void(&update));
    }

    #[rstest]
    fn test_ocm_state_sync_seeds_published_trade_ids_from_cache() {
        use crate::stream::parse::make_trade_id;

        let mut state = OcmState::default();

        // Seeded filled_qty < sm: cumulative-size gate would pass, so only
        // the trade-ids seeded by sync_from_orders can block the fill
        let uo_for_id = crate::stream::messages::UnmatchedOrder {
            id: "bet_seed".to_string(),
            p: Decimal::new(25, 1),
            s: Decimal::new(20, 0),
            side: crate::common::enums::StreamingSide::Back,
            status: crate::common::enums::StreamingOrderStatus::Executable,
            pt: Some(crate::common::enums::StreamingPersistenceType::Lapse),
            ot: crate::common::enums::StreamingOrderType::Limit,
            pd: 1_617_863_365_000,
            bsp: None,
            rfo: Some("O-SEED-001".to_string()),
            rfs: None,
            rc: None,
            rac: None,
            md: None,
            cd: None,
            ld: None,
            avp: Some(Decimal::new(25, 1)),
            sm: Some(Decimal::new(8, 0)),
            sr: None,
            sl: None,
            sc: None,
            sv: None,
            lsrc: None,
        };
        let trade_id = make_trade_id(&uo_for_id).to_string();

        let orders = vec![OrderSyncEntry {
            bet_id: "bet_seed".to_string(),
            venue_order_ids: vec!["bet_seed".to_string()],
            client_order_id: ClientOrderId::from("O-SEED-001"),
            strategy_id: StrategyId::from("S-001"),
            filled_qty: Decimal::new(4, 0),
            avg_px: Decimal::new(25, 1),
            is_closed: false,
            trade_ids: vec![trade_id],
        }];

        state.sync_from_orders(&orders);

        let result = state.fill_tracker.maybe_fill_report(
            &uo_for_id,
            uo_for_id.s,
            InstrumentId::from("1.234567-12345-0.0.BETFAIR"),
            AccountId::from("BETFAIR-001"),
            Currency::from("GBP"),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        assert!(
            result.is_none(),
            "sync_from_orders must seed trade-ids so a known fill is not re-emitted \
             even when the cumulative-size gate would pass",
        );
    }

    #[rstest]
    fn test_ocm_state_sync_from_orders_incremental_fill_after_sync() {
        let mut state = OcmState::default();

        let orders = vec![OrderSyncEntry {
            bet_id: "bet_inc".to_string(),
            venue_order_ids: vec!["bet_inc".to_string()],
            client_order_id: ClientOrderId::from("O-INC-001"),
            strategy_id: StrategyId::from("S-001"),
            filled_qty: Decimal::new(10, 0),
            avg_px: Decimal::new(25, 1),
            is_closed: false,
            trade_ids: Vec::new(),
        }];

        state.sync_from_orders(&orders);

        // Stream update with sm=18 (8 more than synced 10)
        let uo = crate::stream::messages::UnmatchedOrder {
            id: "bet_inc".to_string(),
            p: Decimal::new(25, 1),
            s: Decimal::new(20, 0),
            side: crate::common::enums::StreamingSide::Lay,
            status: crate::common::enums::StreamingOrderStatus::Executable,
            pt: Some(crate::common::enums::StreamingPersistenceType::Persist),
            ot: crate::common::enums::StreamingOrderType::Limit,
            pd: 1_617_863_365_000,
            bsp: None,
            rfo: Some("O-INC-001".to_string()),
            rfs: None,
            rc: None,
            rac: None,
            md: None,
            cd: None,
            ld: None,
            avp: Some(Decimal::new(26, 1)),
            sm: Some(Decimal::new(18, 0)),
            sr: None,
            sl: None,
            sc: None,
            sv: None,
            lsrc: None,
        };

        let instrument_id = InstrumentId::from("1.234567-12345-0.0.BETFAIR");
        let result = state.fill_tracker.maybe_fill_report(
            &uo,
            uo.s,
            instrument_id,
            AccountId::from("BETFAIR-001"),
            Currency::from("GBP"),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        let fill = result.expect("should produce incremental fill of 8");
        assert_eq!(fill.last_qty, Quantity::from("8.00"));
    }

    #[rstest]
    fn test_ocm_state_sync_from_orders_zero_filled_not_synced() {
        let mut state = OcmState::default();

        let orders = vec![OrderSyncEntry {
            bet_id: "bet_zero".to_string(),
            venue_order_ids: vec!["bet_zero".to_string()],
            client_order_id: ClientOrderId::from("O-ZERO-001"),
            strategy_id: StrategyId::from("S-001"),
            filled_qty: Decimal::ZERO,
            avg_px: Decimal::ZERO,
            is_closed: false,
            trade_ids: Vec::new(),
        }];

        state.sync_from_orders(&orders);

        // RFO should still be registered even if no fills
        let rfo = make_customer_order_ref("O-ZERO-001");
        assert!(state.resolve_client_order_id(Some(&rfo)).is_some());

        // A stream update with sm=5 should produce a fill (not blocked by sync)
        let uo = crate::stream::messages::UnmatchedOrder {
            id: "bet_zero".to_string(),
            p: Decimal::new(30, 1),
            s: Decimal::new(10, 0),
            side: crate::common::enums::StreamingSide::Back,
            status: crate::common::enums::StreamingOrderStatus::Executable,
            pt: Some(crate::common::enums::StreamingPersistenceType::Lapse),
            ot: crate::common::enums::StreamingOrderType::Limit,
            pd: 1_617_863_365_000,
            bsp: None,
            rfo: None,
            rfs: None,
            rc: None,
            rac: None,
            md: None,
            cd: None,
            ld: None,
            avp: Some(Decimal::new(30, 1)),
            sm: Some(Decimal::new(5, 0)),
            sr: None,
            sl: None,
            sc: None,
            sv: None,
            lsrc: None,
        };
        let instrument_id = InstrumentId::from("1.234567-12345-0.0.BETFAIR");
        let result = state.fill_tracker.maybe_fill_report(
            &uo,
            uo.s,
            instrument_id,
            AccountId::from("BETFAIR-001"),
            Currency::from("GBP"),
            UnixNanos::default(),
            UnixNanos::default(),
        );
        assert!(
            result.is_some(),
            "zero-filled order should not block new fills"
        );
    }

    #[rstest]
    fn test_ocm_state_sync_multiple_open_and_closed() {
        let mut state = OcmState::default();

        let orders = vec![
            OrderSyncEntry {
                bet_id: "bet_a".to_string(),
                venue_order_ids: vec!["bet_a".to_string()],
                client_order_id: ClientOrderId::from("O-A"),
                strategy_id: StrategyId::from("S-001"),
                filled_qty: Decimal::new(5, 0),
                avg_px: Decimal::new(20, 1),
                is_closed: false,
                trade_ids: Vec::new(),
            },
            OrderSyncEntry {
                bet_id: "bet_b".to_string(),
                venue_order_ids: vec!["bet_b".to_string()],
                client_order_id: ClientOrderId::from("O-B"),
                strategy_id: StrategyId::from("S-001"),
                filled_qty: Decimal::ZERO,
                avg_px: Decimal::ZERO,
                is_closed: true,
                trade_ids: Vec::new(),
            },
            OrderSyncEntry {
                bet_id: "bet_c".to_string(),
                venue_order_ids: vec!["bet_c".to_string()],
                client_order_id: ClientOrderId::from("O-C"),
                strategy_id: StrategyId::from("S-001"),
                filled_qty: Decimal::new(100, 0),
                avg_px: Decimal::new(15, 1),
                is_closed: true,
                trade_ids: Vec::new(),
            },
            OrderSyncEntry {
                bet_id: "bet_d".to_string(),
                venue_order_ids: vec!["bet_d".to_string()],
                client_order_id: ClientOrderId::from("O-D"),
                strategy_id: StrategyId::from("S-001"),
                filled_qty: Decimal::ZERO,
                avg_px: Decimal::ZERO,
                is_closed: false,
                trade_ids: Vec::new(),
            },
        ];

        state.sync_from_orders(&orders);

        // Open orders have RFO registered
        assert!(
            state
                .resolve_client_order_id(Some(&make_customer_order_ref("O-A")))
                .is_some()
        );
        assert!(
            state
                .resolve_client_order_id(Some(&make_customer_order_ref("O-D")))
                .is_some()
        );

        // Closed orders are terminal
        assert!(state.terminal_orders.contains("bet_b"));
        assert!(state.terminal_orders.contains("bet_c"));
        assert!(!state.terminal_orders.contains("bet_a"));
        assert!(!state.terminal_orders.contains("bet_d"));

        assert_eq!(
            state.resolve_client_order_id(Some(&make_customer_order_ref("O-B"))),
            Some(ClientOrderId::from("O-B")),
        );
    }

    fn make_summary(
        bet_id: &str,
        market_id: &str,
        selection_id: u64,
        handicap: Decimal,
        status: BetfairOrderStatus,
        placed_date: &str,
    ) -> CurrentOrderSummary {
        CurrentOrderSummary {
            bet_id: bet_id.to_string(),
            market_id: market_id.to_string(),
            selection_id,
            handicap,
            price_size: crate::http::models::PriceSize {
                price: Decimal::new(20, 1),
                size: Decimal::new(10, 0),
            },
            bsp_liability: Decimal::ZERO,
            side: BetfairSide::Back,
            status,
            persistence_type: PersistenceType::Lapse,
            order_type: BetfairOrderType::Limit,
            placed_date: placed_date.to_string(),
            matched_date: None,
            average_price_matched: None,
            size_matched: None,
            size_remaining: Some(Decimal::new(10, 0)),
            size_lapsed: None,
            size_cancelled: None,
            size_voided: None,
            regulator_auth_code: None,
            regulator_code: None,
            customer_order_ref: None,
            customer_strategy_ref: None,
        }
    }

    #[rstest]
    fn test_select_order_for_query_single_executable() {
        let cid = ClientOrderId::from("O-001");
        let orders = vec![make_summary(
            "bet_1",
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-04-18T10:00:00Z",
        )];
        let expected = make_instrument_id("1.100", 12345, Decimal::ZERO);

        let selected = select_order_for_query(&orders, expected, cid, None);
        assert_eq!(selected.map(|o| o.bet_id.as_str()), Some("bet_1"));
    }

    #[rstest]
    fn test_select_order_for_query_single_terminal() {
        let cid = ClientOrderId::from("O-001");
        let orders = vec![make_summary(
            "bet_1",
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::ExecutionComplete,
            "2026-04-18T10:00:00Z",
        )];
        let expected = make_instrument_id("1.100", 12345, Decimal::ZERO);

        let selected = select_order_for_query(&orders, expected, cid, None);
        assert_eq!(selected.map(|o| o.bet_id.as_str()), Some("bet_1"));
    }

    #[rstest]
    fn test_select_order_for_query_replace_prefers_executable() {
        let cid = ClientOrderId::from("O-001");
        let orders = vec![
            make_summary(
                "bet_old",
                "1.100",
                12345,
                Decimal::ZERO,
                BetfairOrderStatus::ExecutionComplete,
                "2026-04-18T10:00:00Z",
            ),
            make_summary(
                "bet_new",
                "1.100",
                12345,
                Decimal::ZERO,
                BetfairOrderStatus::Executable,
                "2026-04-18T10:05:00Z",
            ),
        ];
        let expected = make_instrument_id("1.100", 12345, Decimal::ZERO);

        let selected = select_order_for_query(&orders, expected, cid, None);
        assert_eq!(selected.map(|o| o.bet_id.as_str()), Some("bet_new"));
    }

    #[rstest]
    fn test_select_order_for_query_multiple_executable_prefers_most_recent() {
        let cid = ClientOrderId::from("O-001");
        let orders = vec![
            make_summary(
                "bet_old",
                "1.100",
                12345,
                Decimal::ZERO,
                BetfairOrderStatus::Executable,
                "2026-04-18T10:00:00Z",
            ),
            make_summary(
                "bet_new",
                "1.100",
                12345,
                Decimal::ZERO,
                BetfairOrderStatus::Executable,
                "2026-04-18T10:05:00Z",
            ),
        ];
        let expected = make_instrument_id("1.100", 12345, Decimal::ZERO);

        let selected = select_order_for_query(&orders, expected, cid, None);
        assert_eq!(selected.map(|o| o.bet_id.as_str()), Some("bet_new"));
    }

    #[rstest]
    fn test_select_order_for_query_multiple_terminal_prefers_most_recent() {
        let cid = ClientOrderId::from("O-001");
        let orders = vec![
            make_summary(
                "bet_old",
                "1.100",
                12345,
                Decimal::ZERO,
                BetfairOrderStatus::ExecutionComplete,
                "2026-04-18T10:00:00Z",
            ),
            make_summary(
                "bet_new",
                "1.100",
                12345,
                Decimal::ZERO,
                BetfairOrderStatus::ExecutionComplete,
                "2026-04-18T10:05:00Z",
            ),
        ];
        let expected = make_instrument_id("1.100", 12345, Decimal::ZERO);

        let selected = select_order_for_query(&orders, expected, cid, None);
        assert_eq!(selected.map(|o| o.bet_id.as_str()), Some("bet_new"));
    }

    #[rstest]
    fn test_select_order_for_query_foreign_only_without_vid_returns_none() {
        let cid = ClientOrderId::from("O-001");
        let orders = vec![make_summary(
            "bet_foreign",
            "1.999",
            99999,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-04-18T10:00:00Z",
        )];
        let expected = make_instrument_id("1.100", 12345, Decimal::ZERO);

        let selected = select_order_for_query(&orders, expected, cid, None);
        assert!(selected.is_none());
    }

    #[rstest]
    fn test_select_order_for_query_foreign_only_with_vid_match_returns_match() {
        let cid = ClientOrderId::from("O-001");
        let orders = vec![make_summary(
            "bet_foreign",
            "1.999",
            99999,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-04-18T10:00:00Z",
        )];
        let expected = make_instrument_id("1.100", 12345, Decimal::ZERO);
        let vid = VenueOrderId::from("bet_foreign");

        let selected = select_order_for_query(&orders, expected, cid, Some(vid));
        assert_eq!(selected.map(|o| o.bet_id.as_str()), Some("bet_foreign"));
    }

    #[rstest]
    fn test_select_order_for_query_foreign_only_vid_mismatch_returns_none() {
        let cid = ClientOrderId::from("O-001");
        let orders = vec![
            make_summary(
                "bet_foreign_1",
                "1.999",
                99999,
                Decimal::ZERO,
                BetfairOrderStatus::Executable,
                "2026-04-18T10:00:00Z",
            ),
            make_summary(
                "bet_foreign_2",
                "1.888",
                88888,
                Decimal::ZERO,
                BetfairOrderStatus::Executable,
                "2026-04-18T10:05:00Z",
            ),
        ];
        let expected = make_instrument_id("1.100", 12345, Decimal::ZERO);
        let vid = VenueOrderId::from("bet_unknown");

        let selected = select_order_for_query(&orders, expected, cid, Some(vid));
        assert!(selected.is_none());
    }

    #[rstest]
    fn test_select_order_for_query_mixed_returns_matching_instrument() {
        let cid = ClientOrderId::from("O-001");
        let orders = vec![
            make_summary(
                "bet_foreign",
                "1.999",
                99999,
                Decimal::ZERO,
                BetfairOrderStatus::Executable,
                "2026-04-18T10:05:00Z",
            ),
            make_summary(
                "bet_match",
                "1.100",
                12345,
                Decimal::ZERO,
                BetfairOrderStatus::ExecutionComplete,
                "2026-04-18T10:00:00Z",
            ),
        ];
        let expected = make_instrument_id("1.100", 12345, Decimal::ZERO);

        let selected = select_order_for_query(&orders, expected, cid, None);
        assert_eq!(selected.map(|o| o.bet_id.as_str()), Some("bet_match"));
    }

    #[rstest]
    fn test_extend_unique_filters_duplicates() {
        let mut candidates: Vec<CurrentOrderSummary> = Vec::new();
        let mut seen: AHashSet<String> = AHashSet::new();

        let orders = vec![
            make_summary(
                "bet_1",
                "1.100",
                12345,
                Decimal::ZERO,
                BetfairOrderStatus::Executable,
                "2026-04-18T10:00:00Z",
            ),
            make_summary(
                "bet_1",
                "1.100",
                12345,
                Decimal::ZERO,
                BetfairOrderStatus::Executable,
                "2026-04-18T10:01:00Z",
            ),
            make_summary(
                "bet_2",
                "1.100",
                12345,
                Decimal::ZERO,
                BetfairOrderStatus::Executable,
                "2026-04-18T10:02:00Z",
            ),
        ];

        extend_unique(&mut candidates, &mut seen, orders);

        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].bet_id, "bet_1");
        assert_eq!(candidates[0].placed_date, "2026-04-18T10:00:00Z");
        assert_eq!(candidates[1].bet_id, "bet_2");
        assert!(seen.contains("bet_1"));
        assert!(seen.contains("bet_2"));
    }

    #[rstest]
    fn test_extend_unique_skips_already_seen() {
        let mut candidates: Vec<CurrentOrderSummary> = vec![make_summary(
            "bet_1",
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-04-18T10:00:00Z",
        )];
        let mut seen: AHashSet<String> = AHashSet::new();
        seen.insert("bet_1".to_string());

        let orders = vec![make_summary(
            "bet_1",
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-04-18T10:05:00Z",
        )];

        extend_unique(&mut candidates, &mut seen, orders);

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].placed_date, "2026-04-18T10:00:00Z");
    }

    #[rstest]
    fn test_list_current_orders_filter_bet_id_sets_only_bet_ids() {
        let params = list_current_orders_filter_bet_id("bet_abc".to_string());

        assert_eq!(
            params.bet_ids.as_deref(),
            Some(&["bet_abc".to_string()][..])
        );
        assert!(params.customer_order_refs.is_none());
        assert!(params.market_ids.is_none());
        assert!(params.order_projection.is_none());
        assert!(params.customer_strategy_refs.is_none());
        assert!(params.date_range.is_none());
        assert!(params.order_by.is_none());
        assert!(params.sort_dir.is_none());
        assert!(params.from_record.is_none());
        assert!(params.record_count.is_none());
    }

    #[rstest]
    fn test_list_current_orders_filter_ref_sets_only_customer_order_refs() {
        let params = list_current_orders_filter_ref("rfo_abc".to_string());

        assert_eq!(
            params.customer_order_refs.as_deref(),
            Some(&["rfo_abc".to_string()][..])
        );
        assert!(params.bet_ids.is_none());
        assert!(params.market_ids.is_none());
        assert!(params.order_projection.is_none());
        assert!(params.customer_strategy_refs.is_none());
        assert!(params.date_range.is_none());
        assert!(params.order_by.is_none());
        assert!(params.sort_dir.is_none());
        assert!(params.from_record.is_none());
        assert!(params.record_count.is_none());
    }

    #[rstest]
    fn test_list_current_orders_supplemental_queries_batch_and_deduplicate_ids() {
        let bet_ids: Vec<_> = (0..251).map(|index| format!("bet-{index:03}")).collect();
        let queries = list_current_orders_supplemental_queries(
            bet_ids.iter().chain(&bet_ids).cloned().collect(),
            ["reference-b", "reference-a", "reference-a"]
                .into_iter()
                .map(String::from)
                .collect(),
        );
        let actual: Vec<_> = queries
            .into_iter()
            .map(|query| serde_json::to_value(query).unwrap())
            .collect();
        assert_eq!(
            actual,
            vec![
                serde_json::json!({"betIds": bet_ids[..250], "orderProjection": "ALL"}),
                serde_json::json!({"betIds": bet_ids[250..], "orderProjection": "ALL"}),
                serde_json::json!({"customerOrderRefs": ["reference-a"], "orderProjection": "ALL"}),
                serde_json::json!({"customerOrderRefs": ["reference-b"], "orderProjection": "ALL"}),
            ]
        );
        assert!(
            list_current_orders_supplemental_queries(AHashSet::new(), AHashSet::new()).is_empty()
        );
    }

    #[rstest]
    fn test_order_status_supplemental_ids_use_known_bet_when_reference_is_ambiguous() {
        let first = ClientOrderId::from("first-12345678901234567890123456789012");
        let second = ClientOrderId::from("second-12345678901234567890123456789012");
        let mut state = OcmState::default();
        state.restore_order(
            first,
            StrategyId::from("S-001"),
            VenueOrderId::from("first-old"),
        );
        state.register_pending_replace(first, "first-old".to_string(), Some(Quantity::from(10)));
        state
            .complete_pending_replace(first, "first-old", VenueOrderId::from("first-new"))
            .unwrap();
        state.restore_order(
            second,
            StrategyId::from("S-002"),
            VenueOrderId::from("second-new"),
        );
        let mut order = make_summary(
            "first-new",
            "1.100",
            12345,
            Decimal::ZERO,
            BetfairOrderStatus::Executable,
            "2026-10-01T00:00:00Z",
        );
        order.customer_order_ref = Some(make_customer_order_ref(first.as_str()));
        assert_eq!(
            state.customer_order_ref_resolution(order.customer_order_ref.as_ref().unwrap()),
            Some(CustomerOrderRefResolution::Ambiguous)
        );
        let state = Arc::new(Mutex::new(state));
        assert_eq!(
            order_status_supplemental_ids(&[order], &state.lock()),
            (
                AHashSet::from_iter(["first-old".to_string(), "first-new".to_string(),]),
                AHashMap::new()
            )
        );
    }

    #[rstest]
    fn test_list_current_orders_market_id_batches_respect_betfair_limit() {
        let market_ids = (0..=MAX_LIST_CURRENT_ORDERS_MARKET_IDS)
            .map(|index| format!("1.{index}"))
            .collect::<Vec<_>>();

        let batches = list_current_orders_market_id_batches(Some(market_ids.clone()));

        assert_eq!(
            batches,
            vec![
                Some(market_ids[..MAX_LIST_CURRENT_ORDERS_MARKET_IDS].to_vec()),
                Some(market_ids[MAX_LIST_CURRENT_ORDERS_MARKET_IDS..].to_vec()),
            ],
        );
    }
}
