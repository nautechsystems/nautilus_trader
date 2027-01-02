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
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use nautilus_common::{
    live::{dst::time, sender::EventSender},
    messages::DataEvent,
};
use nautilus_core::{UnixNanos, time::get_atomic_clock_realtime};
use nautilus_live::ExecutionEventEmitter;
use nautilus_model::{
    enums::OrderSide,
    identifiers::{InstrumentId, VenueOrderId},
    instruments::{BinaryOption, InstrumentAny},
    orders::Order,
    reports::PositionStatusReport,
};
use rust_decimal::Decimal;
use tokio_util::sync::CancellationToken;

use super::{
    InstrumentDefinitions, KalshiExecutionSnapshot,
    account::ReservationId,
    collect_recovery_snapshot,
    context::{
        CrossCandidate, IncompleteFillCoverage, OrderPlan, PrivateState, RecoveryContextError,
        RecoveryNotices, RecoverySources, Settlement,
    },
    load_definition, reports,
    snapshot::{RecoverySource, admit_definition},
    submit::POST_ONLY_CROSS_REASON,
    timestamp,
};
use crate::{
    common::enums::MarketStatus,
    config::KalshiExecutionClientConfig,
    http::{
        client::KalshiHttpClient,
        models::{Field, Market, OrderStatus as VenueStatus},
        query::{AccountQuery, SettlementsQuery},
    },
    websocket::{
        client::{KalshiWebSocketClient, KalshiWsEvent},
        messages::KalshiWsMessage,
    },
};

pub(super) enum PrivateStreamCommand {
    Refresh,
}

impl PrivateStreamCommand {
    async fn next_refresh(
        requests: &mut tokio::sync::mpsc::UnboundedReceiver<Self>,
    ) -> Option<Self> {
        let request = requests.recv().await?;
        for _ in 0..requests.len() {
            let _ = requests.try_recv();
        }

        Some(request)
    }
}

pub(super) struct PrivateStream {
    pub(super) config: KalshiExecutionClientConfig,
    pub(super) http: KalshiHttpClient,
    pub(super) emitter: ExecutionEventEmitter,
    pub(super) data_sender: Option<EventSender<DataEvent>>,
    pub(super) state: Arc<Mutex<PrivateState>>,
    pub(super) definitions: Arc<InstrumentDefinitions>,
    pub(super) instruments: HashSet<InstrumentId>,
    pub(super) ready: Arc<AtomicBool>,
    pub(super) ws_client: KalshiWebSocketClient,
}

type PrivateReceiver = tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>;
pub(super) type PrivateReceivers = VecDeque<PrivateReceiver>;

struct PrivateReceiverGuard {
    receivers: PrivateReceivers,
    return_to: Option<tokio::sync::oneshot::Sender<PrivateReceivers>>,
    ready: Arc<AtomicBool>,
}

impl PrivateReceiverGuard {
    async fn drain(&mut self, stream: &PrivateStream, remaining: usize) {
        while self.receivers.len() > remaining {
            let receiver = self.receivers.front_mut().expect("retiring receiver");
            receiver.close();

            while let Some(event) = receiver.recv().await {
                if let KalshiWsEvent::Message { message, .. } = event
                    && let Err(e) = stream.notice(&message, None)
                {
                    log::warn!("Kalshi retiring private notification requires recovery: {e}");
                }
            }

            self.receivers.pop_front();
        }

        if self.receivers.is_empty() {
            self.receivers = VecDeque::new();
        }
    }
}

impl Drop for PrivateReceiverGuard {
    fn drop(&mut self) {
        self.ready.store(false, Ordering::Release);

        if let Some(return_to) = self.return_to.take() {
            let _ = return_to.send(std::mem::take(&mut self.receivers));
        }
    }
}

impl PrivateStream {
    pub(super) fn run(
        self,
        receiver: PrivateReceiver,
        requests: tokio::sync::mpsc::UnboundedReceiver<PrivateStreamCommand>,
        cancellation: CancellationToken,
        startup: tokio::sync::oneshot::Sender<anyhow::Result<()>>,
    ) -> impl Future<Output = ()> + Send + 'static {
        let ownership = self.own_receiver(receiver);
        async move {
            match ownership {
                Ok(owner) => self.run_owned(owner, requests, cancellation, startup).await,
                Err(e) => {
                    let _ = startup.send(Err(e));
                }
            }
        }
    }

    fn own_receiver(&self, receiver: PrivateReceiver) -> anyhow::Result<PrivateReceiverGuard> {
        let (return_to, returned) = tokio::sync::oneshot::channel();
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("private state lock is poisoned"))?;

        let mut receivers = match state.receiver_return.as_mut() {
            Some(prior) => prior
                .try_recv()
                .context("prior private stream did not return receiver ownership")?,
            None => VecDeque::new(),
        };

        state.receiver_return = Some(returned);
        drop(state);
        receivers.push_back(receiver);
        Ok(PrivateReceiverGuard {
            receivers,
            return_to: Some(return_to),
            ready: Arc::clone(&self.ready),
        })
    }

    async fn run_owned(
        &self,
        mut owner: PrivateReceiverGuard,
        mut requests: tokio::sync::mpsc::UnboundedReceiver<PrivateStreamCommand>,
        cancellation: CancellationToken,
        startup: tokio::sync::oneshot::Sender<anyhow::Result<()>>,
    ) {
        let mut startup = Some(startup);
        self.invalidate();
        owner.drain(self, 1).await;

        let mut interval = time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

        loop {
            let receiver = owner.receivers.back_mut().expect("active private receiver");
            let recover = tokio::select! {
                biased;
                () = cancellation.cancelled() => break,
                request = PrivateStreamCommand::next_refresh(&mut requests) => match request {
                    Some(PrivateStreamCommand::Refresh) => true,
                    None => break,
                },
                event = receiver.recv() => match event {
                    Some(KalshiWsEvent::Ready { .. }) => {
                        self.invalidate();
                        true
                    }
                    Some(KalshiWsEvent::Error { message, .. }) => {
                        self.invalidate();
                        log::warn!("Kalshi private stream requires recovery: {message}");
                        false
                    }
                    Some(KalshiWsEvent::Message { message, .. }) => {
                        self.notice(&message, None).unwrap_or_else(|e| {
                            log::warn!("Kalshi private notification requires authoritative recovery: {e}");
                            true
                        })
                    },
                    Some(_) => false,
                    None => break,
                },
                _ = interval.tick() => self.ws_client.is_active(),
            };

            if !recover {
                continue;
            }

            let result = tokio::select! {
                biased;
                () = cancellation.cancelled() => break,
                result = self.recover(receiver, &cancellation, &mut startup) => result,
            };

            match result {
                Ok(RecoveryOutcome::Complete) => {}
                Ok(RecoveryOutcome::Incomplete(e)) => {
                    log::debug!(
                        "Kalshi private recovery applied venue evidence, readiness pending: {e:#}"
                    );
                }
                Err(e) => {
                    let fatal = e.downcast_ref::<RecoveryContextError>().is_some();
                    self.invalidate();
                    log::warn!("Kalshi private recovery remains incomplete: {e}");

                    if fatal && let Some(startup) = startup.take() {
                        let _ = startup.send(Err(e));
                        break;
                    }
                }
            }
        }

        self.invalidate();
        owner.drain(self, 0).await;

        if let Err(e) = self.ws_client.stop().await {
            log::warn!("Kalshi private shutdown failed: {e}");
        }
    }

    async fn recover(
        &self,
        receiver: &mut PrivateReceiver,
        token: &CancellationToken,
        startup: &mut Option<tokio::sync::oneshot::Sender<anyhow::Result<()>>>,
    ) -> anyhow::Result<RecoveryOutcome> {
        let prepared = self.prepare_recovery(receiver).await?;
        self.complete_recovery(prepared, receiver, token, startup)
    }

    async fn prepare_recovery(
        &self,
        receiver: &mut PrivateReceiver,
    ) -> anyhow::Result<PreparedRecovery> {
        let epoch = self
            .ws_client
            .connection_epoch()
            .context("private transport is not active")?;
        let reject_through = self
            .state
            .lock()
            .expect("private state lock is not poisoned")
            .begin_recovery_reads();
        let mut notices = RecoveryNotices::default();
        self.scope_position_notices(receiver, &mut notices).await?;

        let query = self.config.account_query();

        let collected = self.collect(receiver, &query, &mut notices).await?;
        let prepared = self
            .prepare(
                receiver,
                &mut notices,
                &collected.snapshot,
                collected.started_at,
            )
            .await;

        let (settlements, orders) = match prepared {
            Ok(prepared) => prepared,
            Err(e) => {
                self.confirm_orders_after_failed_preparation(
                    &collected.snapshot,
                    epoch,
                    receiver,
                    &mut notices,
                );
                return retry_if_active(Err(e), collected.cash_changed || notices.received());
            }
        };

        let snapshot = &collected.snapshot;
        let holds = &orders.holds;

        let mut external_leaves = HashMap::new();

        for source in &snapshot.orders {
            let venue_id = VenueOrderId::new_checked(&source.order_id)?;
            if holds.contains_key(&ReservationId::Venue(venue_id)) {
                let id = crate::common::parse::parse_instrument_id(&source.ticker)?;
                let side = reports::direction(source.book_side, source.outcome_side)?;
                let leaves: &mut Decimal =
                    external_leaves.entry((id, side)).or_insert(Decimal::ZERO);
                *leaves = leaves
                    .checked_add(source.remaining_count_fp.0)
                    .context("external Kalshi remaining quantity overflow")?;
            }
        }

        Ok(PreparedRecovery {
            epoch,
            reject_through,
            collected,
            notices,
            settlements,
            orders,
            external_leaves,
        })
    }

    fn complete_recovery(
        &self,
        mut prepared: PreparedRecovery,
        receiver: &PrivateReceiver,
        token: &CancellationToken,
        startup: &mut Option<tokio::sync::oneshot::Sender<anyhow::Result<()>>>,
    ) -> anyhow::Result<RecoveryOutcome> {
        let epoch = prepared.epoch;
        let collected = &prepared.collected;
        let snapshot = &collected.snapshot;
        let plans = &mut prepared.orders.plans;
        let incomplete_fills = prepared.orders.incomplete_fills;
        anyhow::ensure!(
            self.ws_client.connection_epoch() == Some(epoch),
            "private connection changed during recovery"
        );
        let mut state = self
            .state
            .lock()
            .expect("private state lock is not poisoned");

        if !state.generation_allows_recovery(token) {
            return Ok(RecoveryOutcome::Incomplete(anyhow::anyhow!(
                "private recovery generation retired"
            )));
        }

        // REST reads can predate admitted reports; settling or advancing past them is unsafe
        anyhow::ensure!(
            !state.reports_admitted,
            "execution reports were admitted during recovery"
        );

        for source in &snapshot.orders {
            state.source_order(source)?;
        }

        let prepared_count = plans.len();
        plans.retain(|plan| state.plan_is_current(plan));

        let amendments = state.check_amendments(plans);
        let mapped = plans.iter().all(|plan| plan.mapped);

        let mut crosses =
            if plans.len() == prepared_count && !incomplete_fills && amendments.is_ok() {
                state.cross_candidates(
                    prepared.reject_through,
                    self.emitter.account_id(),
                    &collected.sources,
                    snapshot,
                    plans,
                )
            } else {
                Vec::new()
            };

        // REST can lack notices received after its reads began; those wait for the next pass
        let (coverage, pending) = match state.check_recovery_notices_with_crosses(
            snapshot,
            plans,
            &prepared.notices,
            u64::MAX,
            &crosses,
        ) {
            Ok(()) => (Ok(u64::MAX), None),
            Err(e) => {
                crosses.clear();

                (
                    state
                        .check_recovery_notices(
                            snapshot,
                            plans,
                            &prepared.notices,
                            collected.notices_cutoff,
                        )
                        .map(|()| collected.notices_cutoff),
                    Some(e.context("REST lacks notices received after its reads began")),
                )
            }
        };

        let coverage = coverage.and_then(|covered| {
            anyhow::ensure!(!incomplete_fills, IncompleteFillCoverage);
            Ok(covered)
        });

        prepared
            .orders
            .holds
            .extend(pending_holds(&state, snapshot)?);

        let openings = retry_if_active(
            state.openings(plans, &snapshot.positions, &prepared.settlements),
            collected.cash_changed || prepared.notices.received() || incomplete_fills,
        )?;
        state.check_settlements(plans, &prepared.settlements, &crosses)?;
        let projected = state.preview(plans, &openings, &prepared.settlements, &crosses)?;
        let positions = self.prepare_positions(snapshot, &projected)?;

        let exposure_changed =
            projected != state.positions || prepared.external_leaves != state.external_leaves;
        let has_crosses = !crosses.is_empty();

        if exposure_changed
            || plans.iter().any(OrderPlan::has_events)
            || coverage.is_err()
            || has_crosses
        {
            self.ready.store(false, Ordering::Release);
            state.invalidate_coverage();
        }

        let ts_event = collected.ts_event;
        let started_at = collected.started_at;
        state.ledger.refresh(
            collected.balance,
            std::mem::take(&mut prepared.orders.holds),
        )?;
        state.record_execution(plans);
        state.positions = openings;
        let covered = coverage.as_ref().ok().copied().filter(|_| mapped);

        let applied =
            self.apply_recovery(&mut state, prepared, positions, crosses, covered, |state| {
                self.check_publication(state, token, receiver, epoch, has_crosses)
            });

        let outcome = match (applied, coverage) {
            (Err(e), _) => Err(e),
            (Ok(Some(outcome)), _) => Ok(outcome),
            (Ok(None), Err(e)) => Ok(RecoveryOutcome::Incomplete(e)),
            (Ok(None), Ok(_)) => {
                if mapped && !has_crosses {
                    state.advance_recovery(started_at);
                }

                Ok(pending.map_or(RecoveryOutcome::Complete, RecoveryOutcome::Incomplete))
            }
        };

        if let Some(outcome) = self.publish_recovery_balance(
            &mut state,
            outcome,
            epoch,
            ts_event,
            has_crosses.then_some(started_at),
        )? {
            return Ok(outcome);
        }

        let ready = amendments
            .inspect_err(|e| log::debug!("Kalshi command admission remains blocked: {e}"))
            .is_ok();
        state.batches_blocking_admission.clear();
        self.ready.store(ready, Ordering::Release);

        if let Some(startup) = startup.take() {
            let _ = startup.send(Ok(()));
        }

        Ok(RecoveryOutcome::Complete)
    }

    fn apply_recovery(
        &self,
        state: &mut PrivateState,
        prepared: PreparedRecovery,
        mut positions: Vec<PositionStatusReport>,
        crosses: Vec<CrossCandidate>,
        covered: Option<u64>,
        check: impl Fn(&PrivateState) -> anyhow::Result<Option<RecoveryOutcome>>,
    ) -> anyhow::Result<Option<RecoveryOutcome>> {
        state.apply_plans(prepared.orders.plans, &self.emitter)?;

        if let Some(covered) = covered {
            state.clear_notices(covered, &crosses);
        }

        let ts_init = prepared.collected.snapshot.ts_init;
        let deferred = self.apply_settlements(
            state,
            prepared.settlements,
            &mut positions,
            !crosses.is_empty(),
            ts_init,
        )?;

        for position in positions {
            state.apply_position(position, &self.emitter)?;
        }

        state.external_leaves = prepared.external_leaves;

        if !crosses.is_empty()
            && let Some(outcome) = self.publish_crosses(
                state,
                crosses,
                deferred,
                prepared.reject_through,
                ts_init,
                &check,
            )?
        {
            return Ok(Some(outcome));
        }

        check(state)
    }

    fn apply_settlements(
        &self,
        state: &mut PrivateState,
        settlements: Vec<Settlement>,
        positions: &mut Vec<PositionStatusReport>,
        has_crosses: bool,
        ts_init: UnixNanos,
    ) -> anyhow::Result<Vec<DeferredSettlement>> {
        let barrier = Arc::clone(&state.barrier);
        let mut deferred = Vec::new();

        for settlement in settlements {
            let id = settlement.instrument_id;
            let pending_notice = state.has_market_notice(id);
            if pending_notice && !has_crosses {
                continue;
            }

            let definition = self
                .instrument_definition(&id)
                .context("settlement instrument definition missing")?;

            if pending_notice {
                // Full coverage with crosses retains only their exact notices,
                // so defer this settlement and any later current report for the market.
                let reports = positions
                    .extract_if(.., |report| report.instrument_id == id)
                    .collect::<Vec<_>>();
                deferred.push((settlement, definition, reports));
            } else {
                state.settle(
                    &definition,
                    settlement.value,
                    settlement.ts_event,
                    ts_init,
                    &self.emitter,
                    &mut barrier.lock().expect("settlement barrier lock"),
                )?;
            }
        }

        Ok(deferred)
    }

    fn publish_crosses(
        &self,
        state: &mut PrivateState,
        crosses: Vec<CrossCandidate>,
        deferred: Vec<DeferredSettlement>,
        reject_through: u64,
        ts_init: UnixNanos,
        check: impl Fn(&PrivateState) -> anyhow::Result<Option<RecoveryOutcome>>,
    ) -> anyhow::Result<Option<RecoveryOutcome>> {
        let barrier = Arc::clone(&state.barrier);
        let mut barrier = barrier.lock().expect("settlement barrier lock");
        for (settlement, _, _) in &deferred {
            barrier.check_signature(
                settlement.instrument_id,
                settlement.value,
                settlement.ts_event,
            )?;
        }

        let mut staged = Vec::with_capacity(crosses.len());

        for candidate in crosses {
            if !state.cross_is_current(
                candidate,
                reject_through,
                self.emitter.account_id(),
                &barrier,
            ) {
                return Ok(Some(RecoveryOutcome::Incomplete(anyhow::anyhow!(
                    "post-only cross recovery evidence changed"
                ))));
            }

            let rejection = state.stage_rejection(
                candidate.client,
                POST_ONLY_CROSS_REASON,
                true,
                &self.emitter,
                state.orders[&candidate.client]
                    .order
                    .last_event()
                    .causation_id(),
            )?;
            staged.push((candidate, rejection));
        }

        for (candidate, rejection) in staged {
            if let Some(outcome) = check(state)? {
                return Ok(Some(outcome));
            }

            let order = state.route_rejection(candidate.client, rejection, &self.emitter)?;
            barrier.receipt(order);
            state.record_cross_rejection(candidate);
        }

        for (settlement, definition, reports) in deferred {
            if let Some(outcome) = check(state)? {
                return Ok(Some(outcome));
            }

            if state.has_market_notice(settlement.instrument_id) {
                return Ok(Some(RecoveryOutcome::Incomplete(anyhow::anyhow!(
                    "settlement has uncovered market notices"
                ))));
            }

            state.settle(
                &definition,
                settlement.value,
                settlement.ts_event,
                ts_init,
                &self.emitter,
                &mut barrier,
            )?;

            for report in reports {
                state.apply_position(report, &self.emitter)?;
            }
        }

        Ok(None)
    }

    fn publish_recovery_balance(
        &self,
        state: &mut PrivateState,
        outcome: anyhow::Result<RecoveryOutcome>,
        epoch: (u64, u64),
        ts_event: UnixNanos,
        advance: Option<UnixNanos>,
    ) -> anyhow::Result<Option<RecoveryOutcome>> {
        if !matches!(outcome, Ok(RecoveryOutcome::Complete)) {
            self.ready.store(false, Ordering::Release);

            if state.epoch.is_some() {
                state.invalidate_coverage();
            }

            let balance = state.publish_balance(&self.emitter, ts_event);
            return outcome.and_then(|outcome| balance.map(|()| Some(outcome)));
        }

        state.epoch = Some(epoch);

        if let Err(e) = state.publish_balance(&self.emitter, ts_event) {
            self.ready.store(false, Ordering::Release);
            state.invalidate_coverage();
            return Err(e);
        }

        if let Some(start) = advance {
            state.advance_recovery(start);
        }

        Ok(None)
    }

    fn check_publication(
        &self,
        state: &PrivateState,
        token: &CancellationToken,
        receiver: &PrivateReceiver,
        epoch: (u64, u64),
        check_cross_input: bool,
    ) -> anyhow::Result<Option<RecoveryOutcome>> {
        if check_cross_input && !self.cross_routing_boundary(receiver, epoch) {
            anyhow::ensure!(
                self.ws_client.connection_epoch() == Some(epoch) && !receiver.is_closed(),
                "private connection changed before post-only cross publication"
            );
            return Ok(Some(RecoveryOutcome::Incomplete(anyhow::anyhow!(
                "private execution input changed before post-only cross publication"
            ))));
        }

        Ok((!state.generation_allows_recovery(token)).then(|| {
            RecoveryOutcome::Incomplete(anyhow::anyhow!("private recovery generation retired"))
        }))
    }

    fn cross_routing_boundary(&self, receiver: &PrivateReceiver, epoch: (u64, u64)) -> bool {
        self.ws_client.connection_epoch() == Some(epoch)
            && !receiver.is_closed()
            && receiver.is_empty()
            && self.ws_client.connection_epoch() == Some(epoch)
            && !receiver.is_closed()
    }

    fn prepare_positions(
        &self,
        snapshot: &KalshiExecutionSnapshot,
        projected: &HashMap<InstrumentId, Decimal>,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        let mut positions = Vec::new();

        for position in &snapshot.positions {
            let id = crate::common::parse::parse_instrument_id(&position.ticker)?;
            let definition = self
                .instrument_definition(&id)
                .context("private position definition missing")?;
            let report = reports::position(
                position,
                &definition,
                self.emitter.account_id(),
                snapshot.ts_init,
            )?;
            anyhow::ensure!(
                projected.get(&id) == Some(&report.signed_decimal_qty),
                "private position does not yet cover fills"
            );
            positions.push(report);
        }

        for (id, net) in projected {
            anyhow::ensure!(
                net.is_zero() || positions.iter().any(|report| report.instrument_id == *id),
                "open position lacks current venue evidence"
            );
        }

        Ok(positions)
    }

    fn confirm_orders_after_failed_preparation(
        &self,
        snapshot: &KalshiExecutionSnapshot,
        epoch: (u64, u64),
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
        notices: &mut RecoveryNotices,
    ) {
        let _ = self.check_preparation(receiver, notices, Ok(()));

        if self.ws_client.connection_epoch() != Some(epoch) {
            return;
        }

        let mut state = self
            .state
            .lock()
            .expect("private state lock is not poisoned");

        let orders: Vec<_> = snapshot
            .orders
            .iter()
            .filter_map(|source| {
                let id = crate::common::parse::parse_instrument_id(&source.ticker).ok()?;
                let definition = self.instrument_definition(&id)?;
                let cached = state.source_order(source).ok()?;
                reports::order(
                    source,
                    &definition,
                    self.emitter.account_id(),
                    cached.as_ref(),
                    snapshot.ts_init,
                )
                .ok()
                .map(|_| source)
            })
            .collect();

        let _ = state.check_order_notices(orders, u64::MAX);
    }

    async fn scope_position_notices(
        &self,
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
        notices: &mut RecoveryNotices,
    ) -> anyhow::Result<()> {
        let pending: Vec<_> = {
            let state = self
                .state
                .lock()
                .expect("private state lock is not poisoned");

            // A fill received during a lookup cannot narrow the window for this pass
            state
                .notices_positions
                .keys()
                .map(|&id| (id, state.has_fill_notice(id)))
                .collect()
        };

        let mut coverage = Ok(());

        for (id, had_fill_notice) in pending {
            if !self
                .definitions
                .read()
                .expect("instrument definitions lock is not poisoned")
                .contains_key(&id)
            {
                let read = crate::providers::KalshiInstrumentProvider::load_market(
                    &self.http,
                    id.symbol.as_str(),
                );
                let market = self
                    .service_recovery(receiver, read, |message| {
                        let result = self.notice(message, Some(notices)).map(|_| ());
                        if coverage.is_ok() {
                            coverage = result;
                        }
                        Ok(())
                    })
                    .await?;
                anyhow::ensure!(
                    market.ticker == id.symbol.as_str(),
                    "private position market identity mismatch"
                );

                let Field::Value(shard) = market.exchange_index else {
                    anyhow::bail!("private position lacks confirmed exchange shard");
                };

                if i64::from(shard) != i64::from(self.config.exchange_index) {
                    self.state
                        .lock()
                        .expect("private state lock is not poisoned")
                        .notices_positions
                        .remove(&id);
                    continue;
                }
            }

            // Explicit fills supersede cumulative volume, which includes pre-recovery trades
            if had_fill_notice {
                continue;
            }

            let mut state = self
                .state
                .lock()
                .expect("private state lock is not poisoned");
            state.start = state
                .orders
                .values()
                .filter(|context| context.order.instrument_id() == id)
                .fold(state.start, |start, context| {
                    start.min(context.order.ts_init())
                });
        }

        coverage
    }

    fn notice(
        &self,
        message: &KalshiWsMessage,
        recovery: Option<&mut RecoveryNotices>,
    ) -> anyhow::Result<bool> {
        let scope = self.config.account_query();
        if !relevant(message, &scope) {
            return Ok(false);
        }

        let mut state = self
            .state
            .lock()
            .expect("private state lock is not poisoned");

        // Serialize notice invalidation with startup account observation
        self.ready.store(false, Ordering::Release);
        state.notice(message, recovery.is_some(), Some(&scope))?;

        if let Some(notices) = recovery {
            notices.record(message)?;
        }

        Ok(true)
    }

    fn check_preparation(
        &self,
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
        notices: &mut RecoveryNotices,
        mut coverage: anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        while let Ok(event) = receiver.try_recv() {
            match event {
                KalshiWsEvent::Ready { .. } | KalshiWsEvent::Error { .. } => {
                    self.invalidate();
                    anyhow::bail!("private connection changed during preparation")
                }
                KalshiWsEvent::Message { message, .. } => {
                    let result = self.notice(&message, Some(notices)).map(|_| ());
                    coverage = coverage.and(result);
                }
                _ => {}
            }
        }

        coverage
    }

    fn invalidate(&self) {
        let mut state = self
            .state
            .lock()
            .expect("private state lock is not poisoned");
        self.ready.store(false, Ordering::Release);
        state.invalidate_coverage();
    }

    fn observe_source(&self, sources: &Mutex<RecoverySources>, source: RecoverySource<'_>) {
        let mut state = self
            .state
            .lock()
            .expect("private state lock is not poisoned");

        if state.has_single_creates() {
            let mut sources = sources.lock().expect("recovery source lock");
            state.observe_recovery_source(&mut sources, source);
        }
    }

    async fn collect(
        &self,
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
        query: &AccountQuery,
        notices: &mut RecoveryNotices,
    ) -> anyhow::Result<CollectedRecovery> {
        let http = self.http.clone();

        let collection = async {
            let sources = Mutex::new(RecoverySources::default());
            let observe = |source: RecoverySource<'_>| self.observe_source(&sources, source);
            let before = http.get_account_balance(query).await?;
            let started_at = get_atomic_clock_realtime().get_time_ns();

            let (notices_cutoff, start, tracked, owned, external, startup_pending): (
                _,
                _,
                Vec<_>,
                Vec<_>,
                Vec<_>,
                _,
            ) = {
                let mut state = self
                    .state
                    .lock()
                    .expect("private state lock is not poisoned");

                (
                    state.begin_recovery(),
                    state.start,
                    state.recovery_targets(),
                    state
                        .orders
                        .values()
                        .filter(|context| !context.order.is_closed())
                        .map(|context| context.order.clone())
                        .collect(),
                    state.external_order_notices(),
                    state.startup_cash.is_some(),
                )
            };

            let mut snapshot = collect_recovery_snapshot(
                &http,
                query,
                start,
                &tracked,
                &owned,
                Some(&observe),
                &self.state,
            )
            .await?;

            for id in external {
                if snapshot
                    .orders
                    .iter()
                    .any(|order| order.order_id == id.as_str())
                {
                    continue;
                }

                let order = http.get_order(id.as_str()).await?.order;
                super::validate_order_scope(&order, query, false)?;
                anyhow::ensure!(
                    order.order_id == id.as_str(),
                    "external order lookup identity mismatch"
                );
                observe(RecoverySource::Order(&order));
                snapshot.orders.push(order);
            }

            let balance = http.get_account_balance(query).await?;
            let total = balance.balance_dollars.0;
            anyhow::ensure!(
                total >= Decimal::ZERO && total.normalize().scale() <= 4,
                "invalid Direct cash precision"
            );
            let seconds =
                u64::try_from(balance.updated_ts).context("negative account timestamp")?;
            let nanos = seconds
                .checked_mul(1_000_000_000)
                .context("account timestamp overflow")?;

            if startup_pending {
                self.state
                    .lock()
                    .expect("private state lock is not poisoned")
                    .check_startup_cash(seconds, &snapshot.fills)?;
            }

            Ok(CollectedRecovery {
                cash_changed: before.balance_dollars != balance.balance_dollars,
                balance: total,
                ts_event: UnixNanos::from(nanos),
                snapshot,
                sources: sources.into_inner().expect("recovery source lock"),
                started_at,
                notices_cutoff,
            })
        };

        self.service_recovery(receiver, collection, |message| {
            self.notice(message, Some(notices)).map(|_| ())
        })
        .await
    }

    async fn service_recovery<T>(
        &self,
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
        read: impl Future<Output = anyhow::Result<T>>,
        mut on_notice: impl FnMut(&KalshiWsMessage) -> anyhow::Result<()>,
    ) -> anyhow::Result<T> {
        tokio::pin!(read);

        loop {
            tokio::select! {
                biased;
                event = receiver.recv() => match event {
                    Some(KalshiWsEvent::Error { .. } | KalshiWsEvent::Ready { .. }) | None => {
                        self.invalidate();
                        anyhow::bail!("private transport changed during recovery");
                    }
                    Some(KalshiWsEvent::Message { message, .. }) => {
                        on_notice(&message)?;
                    }
                    Some(_) => {},
                },
                result = &mut read => return result,
            }
        }
    }

    async fn prepare(
        &self,
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
        notices: &mut RecoveryNotices,
        snapshot: &KalshiExecutionSnapshot,
        started_at: UnixNanos,
    ) -> anyhow::Result<(Vec<Settlement>, PreparedOrders)> {
        let reads = async {
            let settlements = self.prepare_settlements(snapshot).await?;
            self.load_definitions(snapshot, &settlements).await?;
            Ok(settlements)
        };

        let mut coverage = Ok(());
        let settlements = self
            .service_recovery(receiver, reads, |message| {
                let result = self.notice(message, Some(notices)).map(|_| ());
                if coverage.is_ok() {
                    coverage = result;
                }
                Ok(())
            })
            .await?;

        // Plans hold cancellations against every notice received so far
        self.check_preparation(receiver, notices, coverage)?;
        let orders = self.prepare_orders(snapshot, started_at)?;
        Ok((settlements, orders))
    }

    async fn prepare_settlements(
        &self,
        snapshot: &KalshiExecutionSnapshot,
    ) -> anyhow::Result<Vec<Settlement>> {
        let mut settlement_targets: HashSet<_> = {
            let state = self
                .state
                .lock()
                .expect("private state lock is not poisoned");
            state
                .positions
                .keys()
                .chain(state.notices_positions.keys())
                .map(|id| id.symbol.to_string())
                .collect()
        };

        settlement_targets.extend(snapshot.fills.iter().map(|fill| fill.ticker.clone()));
        let settled: Vec<_> = snapshot
            .positions_settled
            .iter()
            .filter(|position| settlement_targets.contains(&position.ticker))
            .collect();
        let mut settlements = Vec::new();

        for position in &settled {
            anyhow::ensure!(
                !snapshot
                    .positions
                    .iter()
                    .any(|current| current.ticker == position.ticker),
                "position appears both current and settled"
            );
            let market = crate::providers::KalshiInstrumentProvider::load_market(
                &self.http,
                &position.ticker,
            )
            .await?;
            anyhow::ensure!(
                self.is_finalized_market(&market, &position.ticker),
                "settlement market identity or shard mismatch"
            );

            let Field::Value(value) = market.settlement_value_dollars else {
                anyhow::bail!("settled position lacks a settlement value");
            };

            let ts_settled = timestamp(&market.settlement_ts)?;
            anyhow::ensure!(
                ts_settled >= timestamp(&Field::Value(position.last_updated_ts))?,
                "settlement predates position evidence"
            );
            let id = crate::common::parse::parse_instrument_id(&position.ticker)?;
            let needs_opening = !self
                .state
                .lock()
                .expect("private state lock is not poisoned")
                .positions
                .contains_key(&id);

            let net = if needs_opening {
                Some(self.settled_net(&position.ticker, ts_settled).await?)
            } else {
                None
            };

            settlements.push(Settlement {
                instrument_id: id,
                value: value.0,
                ts_event: ts_settled,
                net,
            });
        }

        let requests = self
            .state
            .lock()
            .expect("private state lock is not poisoned")
            .barrier
            .lock()
            .expect("settlement barrier lock")
            .requested();

        for (id, value, ts_event) in requests {
            if settlements
                .iter()
                .any(|settlement| settlement.instrument_id == id)
            {
                continue;
            }

            let market = crate::providers::KalshiInstrumentProvider::load_market(
                &self.http,
                id.symbol.as_str(),
            )
            .await?;
            anyhow::ensure!(
                self.is_finalized_market(&market, id.symbol.as_str())
                    && matches!(market.settlement_value_dollars, Field::Value(actual) if actual.0 == value)
                    && timestamp(&market.settlement_ts)? == ts_event,
                "final close lacks authoritative settlement metadata"
            );
            let state = self
                .state
                .lock()
                .expect("private state lock is not poisoned");
            anyhow::ensure!(
                state.positions.get(&id).is_some_and(Decimal::is_zero),
                "final close lacks authoritative flat exposure"
            );
            settlements.push(Settlement {
                instrument_id: id,
                value,
                ts_event,
                net: None,
            });
        }

        Ok(settlements)
    }

    fn is_finalized_market(&self, market: &Market, ticker: &str) -> bool {
        market.ticker == ticker
            && market.status == MarketStatus::Finalized
            && matches!(market.exchange_index, Field::Value(shard) if i64::from(shard) == i64::from(self.config.exchange_index))
    }

    async fn settled_net(&self, ticker: &str, ts_settled: UnixNanos) -> anyhow::Result<Decimal> {
        let page = self
            .http
            .get_all_settlements(
                SettlementsQuery {
                    ticker: Some(ticker.to_string()),
                    subaccount: self.config.subaccount,
                    ..Default::default()
                },
                100,
            )
            .await?;

        anyhow::ensure!(page.complete, "settlement pagination is incomplete");

        let records: Vec<_> = page
            .records
            .iter()
            .filter(|record| {
                record.ticker == ticker
                    && i64::from(record.exchange_index) == i64::from(self.config.exchange_index)
            })
            .collect();

        anyhow::ensure!(
            records.len() == 1,
            "settlement lacks unique contract-count authority"
        );
        let record = records[0];
        anyhow::ensure!(
            record.yes_count_fp.0 >= Decimal::ZERO
                && record.no_count_fp.0 >= Decimal::ZERO
                && timestamp(&Field::Value(record.settled_time))? == ts_settled,
            "settlement counts or timestamp disagree"
        );
        record
            .yes_count_fp
            .0
            .checked_sub(record.no_count_fp.0)
            .context("settled contract count overflow")
    }

    async fn load_definitions(
        &self,
        snapshot: &KalshiExecutionSnapshot,
        settlements: &[Settlement],
    ) -> anyhow::Result<()> {
        let mut needed = HashSet::new();
        for settlement in settlements {
            needed.insert(settlement.instrument_id.symbol.to_string());
        }

        for order in &snapshot.orders {
            needed.insert(order.ticker.clone());
        }

        for position in &snapshot.positions {
            needed.insert(position.ticker.clone());
        }

        {
            let state = self
                .state
                .lock()
                .expect("private state lock is not poisoned");

            for context in state
                .orders
                .values()
                .filter(|context| !context.order.is_closed())
            {
                let order = &context.order;
                needed.insert(order.instrument_id().symbol.to_string());
            }
        }

        for ticker in needed {
            let id = crate::common::parse::parse_instrument_id(&ticker)?;
            if !self
                .definitions
                .read()
                .expect("instrument definitions lock is not poisoned")
                .contains_key(&id)
            {
                let definition = load_definition(&self.http, &ticker, snapshot.ts_init)
                    .await
                    .and_then(|definition| {
                        super::validate_definition(&definition, self.config.exchange_index)?;
                        Ok(definition)
                    });

                admit_definition(&self.definitions, id, definition, |definition| {
                    if let Some(sender) = &self.data_sender {
                        let data = InstrumentAny::BinaryOption(definition.clone()).into();
                        sender
                            .send(DataEvent::Data(data))
                            .map_err(|_| anyhow::anyhow!("private instrument receiver closed"))?;
                    }

                    Ok(())
                })?;
            }
        }

        for definition in self
            .definitions
            .read()
            .expect("instrument definitions lock is not poisoned")
            .values()
        {
            super::validate_definition(definition, self.config.exchange_index)?;
        }

        Ok(())
    }

    fn prepare_orders(
        &self,
        snapshot: &KalshiExecutionSnapshot,
        started_at: UnixNanos,
    ) -> anyhow::Result<PreparedOrders> {
        let mut holds = HashMap::new();
        let mut plans = Vec::new();
        let mut incomplete_fills = false;

        for source in &snapshot.orders {
            let id = crate::common::parse::parse_instrument_id(&source.ticker)?;
            let definition = self
                .instrument_definition(&id)
                .context("private definition missing")?;

            let mut state = self
                .state
                .lock()
                .expect("private state lock is not poisoned");

            anyhow::ensure!(
                state.source_order(source)?.is_some()
                    || source.fill_count_fp.0 <= Decimal::ZERO
                    || self.instruments.contains(&id),
                "external fill instrument must be loaded before execution connects"
            );
            let context = state.recovery_order(source, &definition, &self.emitter, started_at)?;
            let mut rows = snapshot
                .fills
                .iter()
                .filter(|fill| fill.order_id == source.order_id)
                .filter(|fill| {
                    state
                        .observe_recovery_fill(fill)
                        .is_none_or(|expected| expected.as_str() == source.order_id)
                });

            let Some(context) = context else {
                reports::order(
                    source,
                    &definition,
                    self.emitter.account_id(),
                    None,
                    snapshot.ts_init,
                )?;

                let venue_id = VenueOrderId::new_checked(&source.order_id)?;
                let no_fills = rows.next().is_none();

                if source.status == VenueStatus::Canceled
                    && source.fill_count_fp.0 > Decimal::ZERO
                    && no_fills
                    && state.has_disputed_fill(id, venue_id)
                {
                    incomplete_fills = true;
                    continue;
                }

                anyhow::ensure!(
                    source.fill_count_fp.0.is_zero() && no_fills,
                    RecoveryContextError::Order
                );

                if source.status != VenueStatus::Resting {
                    continue;
                }

                let side = reports::direction(source.book_side, source.outcome_side)?;
                holds.insert(
                    ReservationId::Venue(venue_id),
                    super::account::hold(
                        side,
                        source.remaining_count_fp.0,
                        source.yes_price_dollars.0,
                    )?,
                );

                continue;
            };

            let mut fills = Vec::new();

            for fill in rows {
                let mut report = reports::fill(
                    fill,
                    &definition,
                    self.emitter.account_id(),
                    source,
                    snapshot.ts_init,
                )?;
                report.client_order_id = Some(context.client_order_id());
                fills.push(report);
            }

            let fills = state.compare_recovery_fills(
                context.client_order_id(),
                context.events_ref().iter(),
                &fills,
            );

            let (plan, missing_fills) = match state.plan_recovered_order(
                source,
                &fills,
                &definition,
                &self.emitter,
                snapshot.ts_init,
                context.clone(),
            ) {
                Ok(plan) => {
                    let missing = plan.as_ref().is_some_and(|plan| plan.incomplete_fills);
                    (plan, missing)
                }
                Err(e) if e.is::<IncompleteFillCoverage>() => (None, true),
                Err(e) => return Err(e),
            };

            if missing_fills {
                let venue_id = VenueOrderId::new_checked(&source.order_id)?;
                anyhow::ensure!(
                    state.has_disputed_fill(id, venue_id),
                    IncompleteFillCoverage
                );
                incomplete_fills = true;
            }

            if plan
                .as_ref()
                .map_or(!context.is_closed(), OrderPlan::is_open)
            {
                let (qty, price) = if let Some(plan) = &plan {
                    plan.hold_terms()
                } else {
                    (
                        context.leaves_qty().as_decimal(),
                        context
                            .price()
                            .context("stale order lacks cached price")?
                            .as_decimal(),
                    )
                };

                holds.insert(
                    ReservationId::Client(context.client_order_id()),
                    super::account::hold(context.order_side(), qty, price)?,
                );
            }

            if let Some(plan) = plan {
                plans.push(plan);
            }
        }

        Ok(PreparedOrders {
            plans,
            holds,
            incomplete_fills,
        })
    }

    fn instrument_definition(&self, id: &InstrumentId) -> Option<BinaryOption> {
        self.definitions
            .read()
            .expect("instrument definitions lock is not poisoned")
            .get(id)
            .cloned()
    }
}

#[derive(Debug)]
enum RecoveryOutcome {
    Complete,
    Incomplete(anyhow::Error),
}

type DeferredSettlement = (Settlement, BinaryOption, Vec<PositionStatusReport>);

struct PreparedRecovery {
    epoch: (u64, u64),
    reject_through: u64,
    collected: CollectedRecovery,
    notices: RecoveryNotices,
    settlements: Vec<Settlement>,
    orders: PreparedOrders,
    external_leaves: HashMap<(InstrumentId, OrderSide), Decimal>,
}

struct CollectedRecovery {
    balance: Decimal,
    ts_event: UnixNanos,
    cash_changed: bool,
    snapshot: KalshiExecutionSnapshot,
    sources: RecoverySources,
    started_at: UnixNanos,
    notices_cutoff: u64,
}

#[derive(Debug)]
struct PreparedOrders {
    plans: Vec<OrderPlan>,
    holds: HashMap<ReservationId, Decimal>,
    incomplete_fills: bool,
}

// Concurrent execution can explain missing context, so startup retries instead of failing
fn retry_if_active<T>(result: anyhow::Result<T>, active: bool) -> anyhow::Result<T> {
    match result {
        Err(e) if active && e.is::<RecoveryContextError>() => {
            anyhow::bail!("Kalshi account changed during recovery: {e}")
        }
        result => result,
    }
}

// Read under the recovery lock so orders admitted during the pass keep their holds
fn pending_holds(
    state: &PrivateState,
    snapshot: &KalshiExecutionSnapshot,
) -> anyhow::Result<Vec<(ReservationId, Decimal)>> {
    let mut holds = Vec::new();

    for order in state
        .orders
        .values()
        .map(|context| &context.order)
        .filter(|order| !order.is_closed())
    {
        let reported = snapshot.orders.iter().any(|source| {
            source.client_order_id == order.client_order_id().as_str()
                || order
                    .venue_order_id()
                    .is_some_and(|id| id.as_str() == source.order_id)
        });

        if reported {
            continue;
        }

        let price = order.price().context("pending order lacks price")?;
        let hold = super::account::hold(
            order.order_side(),
            order.leaves_qty().as_decimal(),
            price.as_decimal(),
        )?;
        holds.push((ReservationId::Client(order.client_order_id()), hold));
    }

    Ok(holds)
}

fn relevant(message: &KalshiWsMessage, scope: &AccountQuery) -> bool {
    let data = match message {
        KalshiWsMessage::UserOrder(data)
        | KalshiWsMessage::Fill(data)
        | KalshiWsMessage::MarketPosition(data) => data,
        _ => return false,
    };

    let account = data
        .msg
        .get("subaccount")
        .or_else(|| data.msg.get("subaccount_number"));

    let account = match account {
        Some(value) => match value.as_u64() {
            Some(value) => value,
            None => return false,
        },
        None if scope.subaccount == 0 => 0,
        None => return false,
    };

    if account != u64::from(scope.subaccount) {
        return false;
    }

    data.msg
        .get("exchange_index")
        .and_then(serde_json::Value::as_u64)
        .is_none_or(|actual| actual == u64::from(scope.exchange_index))
}

#[cfg(test)]
mod tests {
    #[cfg(not(all(feature = "simulation", madsim)))]
    use nautilus_common::cache::Cache;
    #[cfg(not(all(feature = "simulation", madsim)))]
    use nautilus_core::UUID4;
    use nautilus_core::time::get_atomic_clock_realtime;
    use nautilus_model::{enums::AccountType, types::Currency};
    #[cfg(not(all(feature = "simulation", madsim)))]
    use nautilus_model::{
        identifiers::{ClientOrderId, PositionId},
        orders::OrderAny,
    };
    #[cfg(all(feature = "simulation", madsim))]
    use nautilus_network::dst::net::TcpListener as RecoveryListener;
    use rstest::rstest;
    #[cfg(not(all(feature = "simulation", madsim)))]
    use tokio::net::TcpListener as RecoveryListener;

    use super::*;
    use crate::config::KalshiDataClientConfig;

    #[cfg(not(all(feature = "simulation", madsim)))]
    mod cross_recovery {
        use std::{
            cell::RefCell,
            rc::Rc,
            sync::atomic::AtomicUsize,
            task::{Context as TaskContext, Poll, Wake, Waker},
        };

        use futures_util::{SinkExt, StreamExt};
        use nautilus_common::{
            clients::ExecutionClient,
            messages::{ExecutionEvent, ExecutionReport, execution::QueryOrder},
        };
        use nautilus_live::{
            ExecutionClientCore, runner::AsyncRunner, task::TaskGroup, testing::ExecutionHarness,
        };
        use nautilus_model::{
            data::{Data, InstrumentClose},
            enums::{
                InstrumentCloseType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType,
                PositionSide,
            },
            events::OrderEventAny,
            identifiers::{TradeId, TraderId},
            orders::builder::OrderTestBuilder,
            reports::FillReport,
            types::{Money, Price, Quantity},
        };
        use serde_json::{Value, json};
        use tokio_tungstenite::tungstenite::Message;

        use super::*;
        use crate::{
            common::consts::{KALSHI_CLIENT_ID, KALSHI_VENUE},
            execution::{
                KalshiExecutionClient,
                context::tests::{cross_submission, cross_wire, empty_cross_snapshot},
                settlement::{Registration, publish_close},
                submit::Submission,
            },
            websocket::messages::{KalshiChannel, KalshiSubscription},
        };

        type Output = tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>;

        struct ReadGate {
            path: String,
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Semaphore>,
        }

        #[derive(Default)]
        struct Replies {
            order: Option<Value>,
            fill: Option<Value>,
            future_fill: bool,
            positions: Option<Value>,
            settled: Option<Value>,
            settlement_ts: Option<jiff::Timestamp>,
            fail_positions: bool,
            fail_closing: bool,
            cash: Option<&'static str>,
            gate: Option<ReadGate>,
            requests: Vec<(String, u16)>,
        }

        struct CrossFixture {
            private: PrivateStream,
            cache: Rc<RefCell<Cache>>,
            _harness: ExecutionHarness,
            output: Output,
            transport_events: PrivateReceiver,
            ws_frames: tokio::sync::mpsc::UnboundedSender<Value>,
            replies: Arc<Mutex<Replies>>,
            transport: KalshiDataClientConfig,
            posts: Arc<AtomicUsize>,
            submitted: Vec<OrderAny>,
            wire: Vec<KalshiWsMessage>,
            tasks: Vec<tokio::task::JoinHandle<()>>,
        }

        impl Drop for CrossFixture {
            fn drop(&mut self) {
                for task in &self.tasks {
                    task.abort();
                }
            }
        }

        impl CrossFixture {
            async fn new(count: usize) -> Self {
                Box::pin(Self::with_subaccount(count, 0, None)).await
            }

            async fn with_subaccount(
                count: usize,
                subaccount: u32,
                accounted_fill: Option<VenueOrderId>,
            ) -> Self {
                let (mut first, output, _refresh) = cross_submission("cross-a", false, false, true);
                first.request.subaccount = subaccount;
                let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let ws = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

                let transport = KalshiDataClientConfig {
                    api_key_id: Some("cross-recovery-test".into()),
                    private_key: Some(keys::rsa_pkcs8().into()),
                    base_url_http: Some(format!("http://{}", http.local_addr().unwrap()).into()),
                    base_url_ws: Some(format!("ws://{}", ws.local_addr().unwrap()).into()),
                    ..Default::default()
                };

                let (ws_client, transport_events) =
                    KalshiWebSocketClient::new(transport.clone()).unwrap();
                let (ws_frames, mut frames) = tokio::sync::mpsc::unbounded_channel::<Value>();

                let ws_task = tokio::spawn(async move {
                    loop {
                        let (socket, _) = ws.accept().await.unwrap();
                        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();

                        loop {
                            tokio::select! {
                                frame = socket.next() => match frame {
                                    Some(Ok(Message::Text(text))) => {
                                        let request: Value = serde_json::from_str(&text).unwrap();
                                        assert_eq!(request["cmd"], "subscribe");
                                        let channel = request["params"]["channels"][0].as_str().unwrap();
                                        let sid = match channel {
                                            "fill" => 1,
                                            "user_orders" => 2,
                                            _ => panic!("unexpected private subscription {channel}"),
                                        };
                                        let subscribed = json!({
                                            "type": "subscribed", "id": request["id"],
                                            "msg": {"channel": channel, "sid": sid},
                                        });
                                        socket.send(Message::text(subscribed.to_string())).await.unwrap();
                                    }
                                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                                    Some(Ok(_)) => (),
                                },
                                frame = frames.recv() => {
                                    let Some(frame) = frame else { return };
                                    socket.send(Message::text(frame.to_string())).await.unwrap();
                                },
                            }
                        }
                    }
                }); // tokio-import-ok

                ws_client
                    .subscribe(KalshiSubscription {
                        channel: KalshiChannel::Fill,
                        market_tickers: Vec::new(),
                    })
                    .unwrap();

                ws_client.connect_private().await.unwrap();
                let mut private = stream(&transport);
                private.http = KalshiHttpClient::new_authenticated(&transport).unwrap();
                private.ws_client = ws_client;
                private.config.exchange_index = 3;
                private.config.subaccount = subaccount;
                private.config.account_id = first.emitter.account_id();
                private.config.api_key_id.clone_from(&transport.api_key_id);
                private
                    .config
                    .private_key
                    .clone_from(&transport.private_key);
                private
                    .config
                    .base_url_http
                    .clone_from(&transport.base_url_http);
                private
                    .config
                    .base_url_ws
                    .clone_from(&transport.base_url_ws);
                private.state = Arc::clone(&first.state);
                private.ready = Arc::clone(&first.ready);
                private.emitter = first.emitter.clone();

                let replies = Arc::new(Mutex::new(Replies::default()));
                let posts = Arc::new(AtomicUsize::new(0));
                let server_replies = Arc::clone(&replies);
                let server_posts = Arc::clone(&posts);
                let balance_reads = AtomicUsize::new(0);
                let fixtures: Value =
                    serde_json::from_str(include_str!("../../test_data/rest_responses.json"))
                        .unwrap();

                let http_task = tokio::spawn(serve_recovery_responses(http, move |target| {
                    let path = target.split('?').next().unwrap();
                    let mut replies = server_replies.lock().unwrap();
                    let gate = replies
                        .gate
                        .as_ref()
                        .filter(|gate| path == gate.path)
                        .map(|gate| (Arc::clone(&gate.entered), Arc::clone(&gate.release)));

                    let (status, body) = match path {
                        "/account/limits" => (200, fixtures["limits"].clone()),
                        "/account/endpoint_costs" => (200, fixtures["costs"].clone()),
                        "/portfolio/events/orders" => {
                            server_posts.fetch_add(1, Ordering::SeqCst);
                            (503, fixtures["error"].clone())
                        }
                        "/portfolio/balance" => {
                            let n = balance_reads.fetch_add(1, Ordering::SeqCst);
                            let mut cash = fixtures["balance"].clone();
                            cash["balance_dollars"] = replies.cash.unwrap_or("10.0001").into();

                            (
                                if replies.fail_closing && n % 2 == 1 {
                                    403
                                } else {
                                    200
                                },
                                cash,
                            )
                        }
                        "/historical/cutoff" => (200, fixtures["cutoff"].clone()),
                        "/portfolio/orders" => (
                            200,
                            json!({"orders": replies.order.iter().filter(|row| {
                            !target.contains("status=resting") || row["status"] == "resting"
                        }).collect::<Vec<_>>(), "cursor": ""}),
                        ),
                        "/historical/orders" => (200, fixtures["empty_orders"].clone()),
                        "/portfolio/fills" => {
                            let fill = replies.fill.clone().map(|mut fill| {
                                if replies.future_fill {
                                    let seconds = target
                                        .split('&')
                                        .find_map(|part| part.strip_prefix("max_ts="))
                                        .unwrap()
                                        .parse()
                                        .unwrap();
                                    fill["created_time"] = jiff::Timestamp::from_second(seconds)
                                        .unwrap()
                                        .to_string()
                                        .into();
                                }

                                fill
                            });

                            (
                                200,
                                json!({"fills": fill.into_iter().collect::<Vec<_>>(), "cursor": ""}),
                            )
                        }
                        "/historical/fills" => (200, fixtures["empty_fills"].clone()),
                        "/portfolio/positions" if !target.contains("settlement_status=settled") => {
                            (
                                if replies.fail_positions { 403 } else { 200 },
                                replies
                                    .positions
                                    .clone()
                                    .unwrap_or_else(|| fixtures["empty_positions"].clone()),
                            )
                        }
                        "/portfolio/positions" => (
                            200,
                            replies
                                .settled
                                .clone()
                                .unwrap_or_else(|| fixtures["empty_positions"].clone()),
                        ),
                        "/historical/positions" => (200, fixtures["empty_positions"].clone()),
                        _ if path.starts_with("/portfolio/orders/") => (404, json!({})),
                        _ if path.starts_with("/markets/") => {
                            let definitions: Value = serde_json::from_str(include_str!(
                                "../../test_data/instruments.json"
                            ))
                            .unwrap();
                            let mut market = definitions["definitions"]["live"]["market"].clone();
                            market["exchange_index"] = 3.into();

                            if let Some(ts) = replies.settlement_ts {
                                market["status"] = "finalized".into();
                                market["settlement_value_dollars"] = "1.00".into();
                                market["settlement_ts"] = ts.to_string().into();
                            }

                            (200, json!({"market": market}))
                        }
                        _ if path.starts_with("/events/") => {
                            let definitions: Value = serde_json::from_str(include_str!(
                                "../../test_data/instruments.json"
                            ))
                            .unwrap();
                            let mut event = definitions["definitions"]["live"]["event"].clone();
                            event["exchange_index"] = 3.into();
                            (200, json!({"event": event, "markets": []}))
                        }
                        _ if path.starts_with("/series/") => {
                            let definitions: Value = serde_json::from_str(include_str!(
                                "../../test_data/instruments.json"
                            ))
                            .unwrap();
                            (200, definitions["series"].clone())
                        }
                        _ => panic!("unexpected cross fixture request {target}"),
                    };

                    replies.requests.push((target, status));

                    async move {
                        if let Some((entered, release)) = gate {
                            entered.notify_one();
                            release.acquire_owned().await.unwrap().forget();
                        }

                        (status, body)
                    }
                })); // tokio-import-ok

                let harness = ExecutionHarness::new(
                    first.order.trader_id(),
                    *KALSHI_CLIENT_ID,
                    private.emitter.account_id(),
                    first.definition.clone().into(),
                );

                let mut fixture = Self {
                    private,
                    cache: Rc::clone(harness.cache()),
                    _harness: harness,
                    output,
                    transport_events,
                    ws_frames,
                    replies,
                    transport,
                    posts,
                    submitted: Vec::new(),
                    wire: Vec::new(),
                    tasks: vec![http_task, ws_task],
                };

                if let Some(venue) = accounted_fill {
                    restore_accounted_fill(&fixture, venue);
                }

                if count == 0 {
                    let id = first.order.client_order_id();
                    drop(first);

                    let ExecutionEvent::Order(OrderEventAny::Denied(denied)) =
                        fixture.output.try_recv().unwrap()
                    else {
                        panic!("expected seed order denial");
                    };

                    assert_eq!(denied.client_order_id, id);
                    assert!(fixture.output.is_empty());
                } else {
                    Box::pin(fixture.admit(first)).await;
                }

                if count == 2 {
                    let (second, _output, _refresh) =
                        cross_submission("cross-b", false, false, true);
                    Box::pin(fixture.admit(second)).await;
                }

                fixture
            }

            async fn admit(&mut self, mut submission: Submission) {
                let private = &self.private;
                let (refresh, mut refreshes) = tokio::sync::mpsc::unbounded_channel();
                submission.refresh = refresh;
                submission.state = Arc::clone(&private.state);
                submission.ready = Arc::clone(&private.ready);
                submission.emitter = private.emitter.clone();
                submission.http = private.http.clone();
                submission.ws_client = private.ws_client.clone();
                submission.epoch = private.ws_client.connection_epoch().unwrap();
                let id = submission.order.client_order_id();
                let venue = format!("venue-{id}");
                self.wire
                    .push(serde_json::from_value(cross_wire(&submission.order, &venue)).unwrap());

                {
                    let mut cache = self.cache.borrow_mut();
                    cache
                        .add_instrument(submission.definition.clone().into())
                        .unwrap();
                    cache
                        .add_order(
                            submission.order.clone(),
                            None,
                            Some(*KALSHI_CLIENT_ID),
                            false,
                        )
                        .unwrap();
                }

                private
                    .definitions
                    .write()
                    .unwrap()
                    .insert(submission.definition.id, submission.definition.clone());
                submission.run().await;
                assert!(matches!(
                    refreshes.try_recv().unwrap(),
                    PrivateStreamCommand::Refresh
                ));
                let account = self.output.try_recv().unwrap();
                assert!(matches!(account, ExecutionEvent::Account(_)));
                AsyncRunner::handle_exec_event(account);

                let ExecutionEvent::Order(event @ OrderEventAny::Submitted(_)) =
                    self.output.try_recv().unwrap()
                else {
                    panic!("native submit event missing");
                };

                AsyncRunner::handle_exec_event(ExecutionEvent::Order(event));
                let order = self.cache.borrow().order_owned(&id).unwrap();
                assert_eq!(order.status(), OrderStatus::Submitted);
                self.submitted.push(order);
            }

            fn stream_clone(&self) -> PrivateStream {
                PrivateStream {
                    config: self.private.config.clone(),
                    http: self.private.http.clone(),
                    emitter: self.private.emitter.clone(),
                    data_sender: None,
                    state: Arc::clone(&self.private.state),
                    definitions: Arc::clone(&self.private.definitions),
                    instruments: self.private.instruments.clone(),
                    ready: Arc::clone(&self.private.ready),
                    ws_client: self.private.ws_client.clone(),
                }
            }

            fn client(&self) -> KalshiExecutionClient {
                let mut config = self.private.config.clone();
                config.account_id = self.private.emitter.account_id();

                let core = ExecutionClientCore::new(
                    TraderId::from("TRADER-001"),
                    *KALSHI_CLIENT_ID,
                    *KALSHI_VENUE,
                    OmsType::Netting,
                    config.account_id,
                    AccountType::Cash,
                    Some(Currency::USD()),
                    Rc::clone(&self.cache),
                );

                let mut client = KalshiExecutionClient::new(core, config).unwrap();
                client.private = Arc::clone(&self.private.state);
                client.ready = Arc::clone(&self.private.ready);
                client.ws_client = Some(self.private.ws_client.clone());
                client
            }

            fn id(&self) -> ClientOrderId {
                self.submitted[0].client_order_id()
            }

            fn venue(&self) -> VenueOrderId {
                VenueOrderId::new(format!("venue-{}", self.id()))
            }

            fn notice(&self) {
                for wire in &self.wire {
                    assert!(self.private.notice(wire, None).unwrap());
                }
            }

            fn row(&self, status: &str) -> Value {
                let fixtures: Value =
                    serde_json::from_str(include_str!("../../test_data/rest_responses.json"))
                        .unwrap();
                let mut row = fixtures["order"]["order"].clone();
                let order = &self.submitted[0];
                let now = jiff::Timestamp::now();
                row["order_id"] = self.venue().as_str().into();
                row["client_order_id"] = order.client_order_id().as_str().into();
                row["ticker"] = order.instrument_id().symbol.as_str().into();
                row["status"] = status.into();
                row["book_side"] = "bid".into();
                row["outcome_side"] = "yes".into();
                row["yes_price_dollars"] = "0.60".into();
                row["no_price_dollars"] = "0.40".into();
                row["self_trade_prevention_type"] = "taker_at_cross".into();
                row["initial_count_fp"] = "1.25".into();
                row["remaining_count_fp"] = if status == "resting" { "1.25" } else { "0" }.into();
                row["fill_count_fp"] = "0.00".into();
                row["created_time"] = now.to_string().into();
                row["last_update_time"] = now.to_string().into();
                row["exchange_index"] = 3.into();
                row["subaccount_number"] = 0.into();

                for key in [
                    "maker_fill_cost_dollars",
                    "taker_fill_cost_dollars",
                    "maker_fees_dollars",
                    "taker_fees_dollars",
                ] {
                    row[key] = "0.0000".into();
                }

                row
            }

            fn fill(&self, venue: VenueOrderId) -> Value {
                let fixtures: Value =
                    serde_json::from_str(include_str!("../../test_data/rest_responses.json"))
                        .unwrap();
                let mut fill = fixtures["fills"]["fills"][0].clone();
                let ticker = self.submitted[0].instrument_id().symbol;
                fill["order_id"] = venue.as_str().into();
                fill["ticker"] = ticker.as_str().into();
                fill["market_ticker"] = ticker.as_str().into();
                fill["exchange_index"] = 3.into();
                fill["subaccount_number"] = 0.into();
                fill["created_time"] = jiff::Timestamp::now().to_string().into();
                fill["fill_id"] = format!("trade-{venue}").into();
                fill["trade_id"] = fill["fill_id"].clone();
                fill["outcome_side"] = "yes".into();
                fill["count_fp"] = "0.25".into();
                fill["yes_price_dollars"] = "0.60".into();
                fill["no_price_dollars"] = "0.40".into();
                fill["fee_cost"] = "0.0000".into();
                fill["is_taker"] = false.into();
                fill
            }

            fn positions(&self, net: &str) -> Value {
                let fixtures: Value =
                    serde_json::from_str(include_str!("../../test_data/rest_responses.json"))
                        .unwrap();
                let mut row = fixtures["positions"]["market_positions"][0].clone();
                row["ticker"] = self.submitted[0].instrument_id().symbol.as_str().into();
                row["exchange_index"] = 3.into();
                row["subaccount_number"] = 0.into();
                row["position_fp"] = net.into();
                json!({"market_positions": [row], "event_positions": [], "cursor": ""})
            }

            fn settle_position(&self, net: &str) -> InstrumentClose {
                let mut replies = self.replies.lock().unwrap();
                let now = jiff::Timestamp::now();
                replies.settlement_ts = Some(now);
                replies.settled = Some(self.positions(net));
                replies.positions = None;
                let ts = timestamp(&Field::Value(now)).unwrap();

                InstrumentClose::new(
                    self.submitted[0].instrument_id(),
                    Price::from("1.00"),
                    InstrumentCloseType::ContractExpired,
                    ts,
                    ts,
                )
            }

            fn gate(&self, path: &str) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Semaphore>) {
                let entered = Arc::new(tokio::sync::Notify::new());
                let release = Arc::new(tokio::sync::Semaphore::new(0));
                self.replies.lock().unwrap().gate = Some(ReadGate {
                    path: path.to_owned(),
                    entered: Arc::clone(&entered),
                    release: Arc::clone(&release),
                });

                (entered, release)
            }

            fn drain(&mut self, rejected: usize, recovered: usize) -> usize {
                self.drain_at(rejected, recovered, None)
            }

            fn drain_at(
                &mut self,
                rejected: usize,
                recovered: usize,
                ts_event: Option<UnixNanos>,
            ) -> usize {
                let mut orders = 0;
                let mut markers = 0;
                let mut accounts = 0;

                while let Ok(event) = self.output.try_recv() {
                    match event {
                        ExecutionEvent::Order(event @ OrderEventAny::Rejected(_)) => {
                            self.apply_rejection(event);
                            orders += 1;
                        }
                        ExecutionEvent::Account(account) => {
                            accounts += 1;
                            assert!(account.is_reported);

                            if let Some(ts_event) = ts_event {
                                assert_eq!(account.ts_event, ts_event);
                            }

                            if account
                                .info
                                .as_ref()
                                .is_some_and(|info| info.get("kalshi_session").is_some())
                            {
                                markers += 1;
                            }

                            let balance =
                                self.private.state.lock().unwrap().ledger.balance().unwrap();
                            assert_eq!(account.balances, [balance]);
                            AsyncRunner::handle_exec_event(ExecutionEvent::Account(account));
                            let cache = self.cache.borrow();
                            let cached = cache.account(&self.private.emitter.account_id()).unwrap();
                            assert_eq!(cached.balance(Some(Currency::USD())), Some(&balance));
                        }
                        ExecutionEvent::Report(ExecutionReport::Position(report)) => {
                            let net = self
                                .cache
                                .borrow()
                                .positions_open(
                                    None,
                                    Some(&report.instrument_id),
                                    None,
                                    Some(&report.account_id),
                                    None,
                                )
                                .iter()
                                .map(|position| position.signed_decimal_qty())
                                .sum::<Decimal>();
                            assert_eq!(report.signed_decimal_qty, net);
                        }
                        event => panic!("unexpected recovery event {event:?}"),
                    }
                }

                let balance = self.private.state.lock().unwrap().ledger.balance().unwrap();
                assert_eq!(
                    orders, rejected,
                    "native cross rejection count with {balance:?}"
                );
                assert_eq!(
                    markers, recovered,
                    "recovered account publication count with {balance:?}"
                );
                assert_eq!(self.posts.load(Ordering::SeqCst), self.submitted.len());
                accounts
            }

            fn apply_rejection(&self, event: OrderEventAny) {
                let OrderEventAny::Rejected(rejected) = &event else {
                    panic!("expected native cross rejection");
                };

                assert!(rejected.due_post_only);
                assert!(!rejected.reconciliation);
                assert_eq!(rejected.reason, POST_ONLY_CROSS_REASON);
                let id = event.client_order_id();
                AsyncRunner::handle_exec_event(ExecutionEvent::Order(event));
                let applied = self.cache.borrow().order_owned(&id).unwrap();
                assert_eq!(applied.status(), OrderStatus::Rejected);
                assert!(applied.venue_order_id().is_none());
                assert!(applied.filled_qty().is_zero());
                assert!(applied.trade_ids().is_empty());
            }

            fn apply_ordinary_cancel(&mut self, id: ClientOrderId) {
                for status in [OrderStatus::Accepted, OrderStatus::Canceled] {
                    let ExecutionEvent::Order(event) = self.output.try_recv().unwrap() else {
                        panic!("expected ordinary order event");
                    };

                    assert_eq!(event.client_order_id(), id);
                    AsyncRunner::handle_exec_event(ExecutionEvent::Order(event));
                    assert_eq!(self.cache.borrow().order(&id).unwrap().status(), status);
                }
            }

            fn apply_flat_report(&mut self, ts_last: UnixNanos, ts_init: UnixNanos) {
                let ExecutionEvent::Report(ExecutionReport::Position(report)) =
                    self.output.try_recv().unwrap()
                else {
                    panic!("expected flat position before balance");
                };

                assert_eq!(report.account_id, self.private.emitter.account_id());
                assert_eq!(report.instrument_id, self.submitted[0].instrument_id());
                assert_eq!(report.position_side, PositionSide::Flat);
                assert!(report.quantity.is_zero());
                assert_eq!(report.ts_last, ts_last);
                assert_eq!(report.ts_init, ts_init);
                AsyncRunner::handle_exec_event(ExecutionEvent::Report(ExecutionReport::Position(
                    report,
                )));
            }

            fn assert_retained_crosses(&self, expected: &[usize]) {
                let state = self.private.state.lock().unwrap();
                let candidates = state.cross_candidates(
                    u64::MAX,
                    self.private.emitter.account_id(),
                    &RecoverySources::default(),
                    &empty_cross_snapshot(),
                    &[],
                );
                let clients: Vec<_> = candidates
                    .iter()
                    .map(|candidate| candidate.client)
                    .collect();
                let expected: Vec<_> = expected
                    .iter()
                    .map(|&index| self.submitted[index].client_order_id())
                    .collect();
                assert_eq!(clients, expected);
            }

            fn held(&self, expected: &[bool]) {
                let state = self.private.state.lock().unwrap();
                let balance = state.ledger.balance().unwrap();
                let hold = Decimal::new(75, 2);
                let locked = hold * Decimal::from(expected.iter().filter(|&&held| held).count());
                assert_eq!(balance.total.as_decimal(), Decimal::new(100_001, 4));
                assert_eq!(balance.locked.as_decimal(), locked);
                assert_eq!(
                    balance.free.as_decimal(),
                    balance.total.as_decimal() - locked
                );
                let cache = self.cache.borrow();

                for (order, &held) in self.submitted.iter().zip(expected) {
                    let id = order.client_order_id();
                    assert_eq!(state.ledger.client_reservation(id), held.then_some(hold));

                    let status = if held {
                        OrderStatus::Submitted
                    } else {
                        OrderStatus::Rejected
                    };

                    assert_eq!(state.orders[&id].order.status(), status);
                    assert_eq!(cache.order(&id).unwrap().status(), status);
                }
            }

            async fn decoded_fill(&mut self, venue: VenueOrderId) -> KalshiWsEvent {
                let fill = self.fill(venue);
                self.ws_frames
                    .send(json!({
                        "type": "fill", "sid": 1, "msg": {
                            "trade_id": fill["fill_id"], "fill_id": fill["fill_id"],
                            "order_id": venue.as_str(), "market_ticker": fill["ticker"],
                            "ticker": fill["ticker"], "exchange_index": 3,
                            "subaccount": 0, "book_side": "bid", "outcome_side": "yes",
                            "count_fp": "0.25", "yes_price_dollars": "0.60",
                            "no_price_dollars": "0.40", "fee_cost": "0.0000", "is_taker": false,
                            "ts_ms": jiff::Timestamp::now().as_millisecond(),
                        }
                    }))
                    .unwrap();

                loop {
                    let event = self.transport_events.recv().await.unwrap();

                    if let KalshiWsEvent::Message {
                        message: KalshiWsMessage::Fill(data),
                        ..
                    } = &event
                    {
                        assert_eq!(data.msg["order_id"], venue.as_str());
                        return event;
                    }
                }
            }

            async fn reconnect_transport(&mut self) {
                self.private.ws_client.stop().await.unwrap();
                let (ws, transport_events) =
                    KalshiWebSocketClient::new(self.transport.clone()).unwrap();
                ws.subscribe(KalshiSubscription {
                    channel: KalshiChannel::Fill,
                    market_tickers: Vec::new(),
                })
                .unwrap();

                ws.connect_private().await.unwrap();
                self.private.ws_client = ws;
                self.transport_events = transport_events;
            }
        }

        fn private_message(message: KalshiWsMessage) -> KalshiWsEvent {
            KalshiWsEvent::Message {
                generation: 0,
                message,
            }
        }

        fn fill_notice(fixture: &CrossFixture, venue: VenueOrderId) -> KalshiWsEvent {
            let fill = fixture.fill(venue);
            private_message(
                serde_json::from_value(json!({"type": "fill", "sid": 1, "msg": {
                    "trade_id": fill["fill_id"], "order_id": venue.as_str(),
                    "market_ticker": fill["ticker"], "exchange_index": 3
                }}))
                .unwrap(),
            )
        }

        fn admit_unrelated_report(private: &PrivateStream, instrument: InstrumentId) {
            let report = FillReport::new(
                private.emitter.account_id(),
                instrument,
                "independent-venue".into(),
                TradeId::from("independent-fill"),
                OrderSide::Buy,
                Quantity::from("0.25"),
                Price::from("0.60"),
                Money::from_decimal_exact(Decimal::new(1, 4), Currency::USD()).unwrap(),
                LiquiditySide::Maker,
                None,
                None,
                UnixNanos::from(1000),
                get_atomic_clock_realtime().get_time_ns(),
                None,
            );

            let mut state = private.state.lock().unwrap();
            state
                .admit_checked_reports(&Cache::default(), &[], &[report], None)
                .unwrap();
            assert!(state.reports_admitted);
        }

        #[rstest]
        #[case::primary_implicit(0, None, None, Some(json!(3)), true)]
        #[case::numbered_match(7, Some(7), None, Some(json!(3)), true)]
        #[case::numbered_missing(7, None, None, Some(json!(3)), false)]
        #[case::wrong_account(7, Some(8), None, Some(json!(3)), false)]
        #[case::conflicting_aliases(7, Some(7), Some(8), Some(json!(3)), false)]
        #[case::wrong_shard(0, None, None, Some(json!(2)), false)]
        #[case::absent_shard(0, None, None, None, false)]
        #[case::malformed_shard(0, None, None, Some(json!("3")), false)]
        #[tokio::test]
        async fn post_only_cross_account_scope(
            #[case] configured: u32,
            #[case] account: Option<u32>,
            #[case] alias: Option<u32>,
            #[case] shard: Option<Value>,
            #[case] expected: bool,
        ) {
            let mut fixture = Box::pin(CrossFixture::with_subaccount(1, configured, None)).await;
            let order = &fixture.submitted[0];
            let mut wire = cross_wire(order, fixture.venue().as_str());
            let body = wire["msg"].as_object_mut().unwrap();

            for (key, value) in [
                ("subaccount", account.map(Value::from)),
                ("subaccount_number", alias.map(Value::from)),
                ("exchange_index", shard),
            ] {
                if let Some(value) = value {
                    body.insert(key.to_owned(), value);
                } else {
                    body.remove(key);
                }
            }

            let message = serde_json::from_value(wire).unwrap();
            let read = fixture.private.notice(&message, None).unwrap();
            assert_eq!(
                read,
                (account == Some(configured) || account.is_none() && configured == 0)
                    && body_scope(&message)
            );
            let (_sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let _ = recover_fixture(&fixture.private, &mut receiver)
                .await
                .unwrap();
            fixture.drain(usize::from(expected), usize::from(expected || !read));
            fixture.held(&[!expected]);
        }

        fn body_scope(message: &KalshiWsMessage) -> bool {
            let KalshiWsMessage::UserOrder(data) = message else {
                unreachable!()
            };

            data.msg["exchange_index"]
                .as_u64()
                .is_none_or(|shard| shard == 3)
        }

        #[rstest]
        #[case::clean("clean")]
        #[case::scoping("scoping")]
        #[case::definition("definition")]
        #[case::closing_error("closing_error")]
        #[case::positions_disagree("positions_disagree")]
        #[case::earlier_uncovered("earlier_uncovered")]
        #[case::later_uncovered("later_uncovered")]
        #[case::changed_connection("changed_connection")]
        #[case::unmapped("unmapped")]
        #[case::settlement_unresolved("settlement_unresolved")]
        #[case::settlement_pending_create("settlement_pending_create")]
        #[case::order_send_failure("order_send_failure")]
        #[case::admission_during_read("admission_during_read")]
        #[case::orphan_fill("orphan_fill")]
        #[case::missing_fill_id("missing_fill_id")]
        #[case::incomplete_fills("incomplete_fills")]
        #[case::filtered_order("filtered_order")]
        #[case::filtered_fill("filtered_fill")]
        #[case::resting_then_failed_then_empty("resting_then_failed_then_empty")]
        #[case::queued_after_preparation("queued_after_preparation")]
        #[case::admission_during_opening("admission_during_opening")]
        #[case::unrelated_orphan_fill("unrelated_orphan_fill")]
        #[case::queued_matching_fill_across_shutdown("queued_matching_fill_across_shutdown")]
        #[case::queued_unrelated_fill_across_shutdown("queued_unrelated_fill_across_shutdown")]
        #[case::shutdown_after_preparation("shutdown_after_preparation")]
        #[case::warm_recovery_after_shutdown("warm_recovery_after_shutdown")]
        #[tokio::test]
        async fn post_only_cross_recovery_guards(#[case] case: &str) {
            tokio::time::timeout(Duration::from_secs(80), Box::pin(guards(case)))
                .await
                .unwrap();
        }

        async fn guards(case: &str) {
            match case {
                "shutdown_after_preparation" => {
                    for stop in [
                        "stop",
                        "interval",
                        "rollback",
                        "group_drop",
                        "owner_drop",
                        "zero",
                    ] {
                        Box::pin(stop_after_preparation(stop)).await;
                    }

                    for count in [0, 1, 2] {
                        Box::pin(cancel_during_route(count)).await;
                    }

                    Box::pin(construction_without_poll()).await;
                    return;
                }
                "warm_recovery_after_shutdown" => {
                    Box::pin(warm_recovery()).await;
                    Box::pin(live_query_recovery()).await;
                    return;
                }
                "queued_matching_fill_across_shutdown"
                | "queued_unrelated_fill_across_shutdown" => {
                    let matching = case == "queued_matching_fill_across_shutdown";
                    for shutdown in [ReceiverShutdown::Graceful, ReceiverShutdown::Forced] {
                        Box::pin(queued_fill(matching, shutdown)).await;
                    }

                    if matching {
                        Box::pin(queued_fill(true, ReceiverShutdown::ClosedAdmission)).await;
                    }

                    return;
                }
                _ => (),
            }

            let count = if matches!(
                case,
                "clean"
                    | "order_send_failure"
                    | "unmapped"
                    | "incomplete_fills"
                    | "settlement_unresolved"
                    | "settlement_pending_create"
            ) {
                2
            } else {
                1
            };

            let mut fixture = Box::pin(CrossFixture::new(count)).await;
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let token = CancellationToken::new();
            activate(&fixture.private, &token);
            let later_notice = matches!(
                case,
                "scoping"
                    | "definition"
                    | "resting_then_failed_then_empty"
                    | "orphan_fill"
                    | "missing_fill_id"
                    | "unrelated_orphan_fill"
                    | "admission_during_read"
            );

            if matches!(
                case,
                "unmapped"
                    | "incomplete_fills"
                    | "settlement_unresolved"
                    | "settlement_pending_create"
            ) {
                fixture.private.notice(&fixture.wire[0], None).unwrap();
            } else if !later_notice {
                fixture.notice();
            }

            let orphan = matches!(case, "orphan_fill" | "unrelated_orphan_fill");
            if orphan {
                assert!(matches!(
                    fixture
                        .private
                        .recover(&mut receiver, &token, &mut None)
                        .await
                        .unwrap(),
                    RecoveryOutcome::Complete
                ));
                assert_eq!(fixture.drain(0, 1), 1);
                fixture.held(&[true]);
                assert!(fixture.private.ready.load(Ordering::Acquire));
                fixture.replies.lock().unwrap().requests.clear();
            }

            let instrument = fixture.submitted[0].instrument_id();
            let foreign_fill = || fill_notice(&fixture, "other-venue".into());

            match case {
                "scoping" => {
                    let fixtures: Value =
                        serde_json::from_str(include_str!("../../test_data/rest_responses.json"))
                            .unwrap();
                    let mut row = fixtures["positions"]["market_positions"][0].clone();
                    row["ticker"] = instrument.symbol.as_str().into();
                    row["exchange_index"] = 3.into();
                    row["position_fp"] = "0".into();
                    row["fees_paid_dollars"] = "0".into();
                    row["realized_pnl_dollars"] = "0".into();
                    fixture.replies.lock().unwrap().positions = Some(json!({
                        "market_positions": [row], "event_positions": [], "cursor": "",
                    }));
                    fixture
                        .private
                        .definitions
                        .write()
                        .unwrap()
                        .remove(&instrument);
                    let position: KalshiWsMessage = serde_json::from_value(json!({
                        "type": "market_position", "sid": 1, "msg": {
                            "market_ticker": instrument.symbol.as_str(), "position_fp": "0",
                            "exchange_index": 3, "volume_fp": "0",
                            "realized_pnl_dollars": "0", "fees_paid_dollars": "0",
                        }
                    }))
                    .unwrap();
                    fixture.private.notice(&position, None).unwrap();
                }
                "definition" | "positions_disagree" => {
                    let fixtures: Value =
                        serde_json::from_str(include_str!("../../test_data/rest_responses.json"))
                            .unwrap();
                    let mut row = fixtures["positions"]["market_positions"][0].clone();
                    row["ticker"] = instrument.symbol.as_str().into();
                    row["exchange_index"] = 3.into();
                    row["subaccount_number"] = 0.into();
                    row["position_fp"] = if case == "definition" { "0" } else { "0.50" }.into();
                    fixture.replies.lock().unwrap().positions = Some(json!({
                        "market_positions": [row], "event_positions": [], "cursor": "",
                    }));

                    if case == "definition" {
                        fixture
                            .private
                            .definitions
                            .write()
                            .unwrap()
                            .remove(&instrument);
                    } else {
                        fixture
                            .private
                            .state
                            .lock()
                            .unwrap()
                            .seed_positions([(instrument, Decimal::ZERO, UnixNanos::default())])
                            .unwrap();
                    }
                }
                "earlier_uncovered" => {
                    let KalshiWsEvent::Message { message, .. } = foreign_fill() else {
                        unreachable!()
                    };

                    fixture.private.notice(&message, None).unwrap();
                }
                "closing_error" => fixture.replies.lock().unwrap().fail_closing = true,
                "orphan_fill" | "unrelated_orphan_fill" | "missing_fill_id" | "filtered_fill" => {
                    let venue = if case == "unrelated_orphan_fill" {
                        "other-venue".into()
                    } else {
                        fixture.venue()
                    };

                    let mut replies = fixture.replies.lock().unwrap();
                    let mut fill = fixture.fill(venue);
                    if case == "missing_fill_id" {
                        fill["fill_id"] = "".into();
                    }

                    replies.fill = Some(fill);
                    replies.future_fill = case == "filtered_fill";
                }
                "filtered_order" => {
                    let mut row = fixture.row("canceled");
                    let old = jiff::Timestamp::from_second(jiff::Timestamp::now().as_second() - 1)
                        .unwrap()
                        .to_string();
                    row["created_time"] = old.clone().into();
                    row["last_update_time"] = old.into();
                    fixture.private.state.lock().unwrap().start =
                        get_atomic_clock_realtime().get_time_ns();
                    fixture.replies.lock().unwrap().order = Some(row);
                }
                "resting_then_failed_then_empty" => {
                    let mut replies = fixture.replies.lock().unwrap();
                    replies.order = Some(fixture.row("resting"));
                    replies.fail_positions = true;
                }
                "unmapped" => {
                    let mut row = fixture.row("resting");
                    row["status"] = "unknown".into();
                    row["order_id"] = "unmapped-venue".into();
                    row["client_order_id"] = fixture.submitted[1].client_order_id().as_str().into();
                    fixture.replies.lock().unwrap().order = Some(row);
                }
                "incomplete_fills" => {
                    let mut row = fixture.row("canceled");
                    row["order_id"] = "disputed-venue".into();
                    row["client_order_id"] = fixture.submitted[1].client_order_id().as_str().into();
                    row["fill_count_fp"] = "0.25".into();

                    let KalshiWsEvent::Message { message, .. } = foreign_fill() else {
                        unreachable!()
                    };

                    fixture.private.notice(&message, None).unwrap();
                    let mut fill = fixture.fill("other-venue".into());
                    fill["order_id"] = "disputed-venue".into();
                    let mut replies = fixture.replies.lock().unwrap();
                    replies.fill = Some(fill);
                    replies.order = Some(row);
                }
                "settlement_unresolved"
                | "settlement_pending_create"
                | "queued_after_preparation" => {
                    restore_accounted_fill(&fixture, "prior-settled-venue".into());
                    fixture.settle_position("0.25");

                    if case == "settlement_pending_create" {
                        let (pending, _, _) = cross_submission("cross-b", false, false, true);
                        fixture
                            .private
                            .state
                            .lock()
                            .unwrap()
                            .record_single_create(&fixture.submitted[1], &pending.request);
                    }
                }
                _ => (),
            }

            let gate = match case {
                "scoping" | "definition" => Some(format!("/markets/{}", instrument.symbol)),
                "admission_during_read" | "later_uncovered" | "resting_then_failed_then_empty" => {
                    Some("/portfolio/positions".into())
                }
                "admission_during_opening" => Some("/portfolio/balance".into()),
                _ => None,
            };

            let prepared = if let Some(path) = gate {
                let (entered, release) = fixture.gate(&path);
                let mut ready = Box::pin(entered.notified());
                let mut prepare = Box::pin(fixture.private.prepare_recovery(&mut receiver));
                tokio::select! {
                    biased;
                    () = &mut ready => (),
                    result = &mut prepare => panic!("recovery did not reach {path}: {:?}", result.err()),
                }
                fixture.replies.lock().unwrap().gate = None;
                let private_state = &fixture.private.state;
                let session = private_state.lock().unwrap().session.clone();

                if matches!(case, "admission_during_read" | "admission_during_opening") {
                    admit_unrelated_report(&fixture.private, instrument);
                } else {
                    let event = if case == "later_uncovered" {
                        foreign_fill()
                    } else {
                        private_message(fixture.wire[0].clone())
                    };

                    sender.send(event).unwrap();
                    assert!(futures_util::poll!(&mut prepare).is_pending());
                }

                assert_ne!(private_state.lock().unwrap().session, session);
                release.add_permits(1);
                prepare.await
            } else {
                fixture.private.prepare_recovery(&mut receiver).await
            };

            if matches!(
                case,
                "orphan_fill"
                    | "unrelated_orphan_fill"
                    | "missing_fill_id"
                    | "resting_then_failed_then_empty"
            ) {
                let error = prepared
                    .err()
                    .expect("recovery must fail during collection");

                if orphan {
                    assert!(
                        matches!(
                            error.downcast_ref::<crate::http::error::KalshiHttpError>(),
                            Some(crate::http::error::KalshiHttpError::Parse(message))
                                if message == "fill has no authoritative order evidence"
                        ),
                        "{error:#}"
                    );
                    let replies = fixture.replies.lock().unwrap();
                    let venue = replies.fill.as_ref().unwrap()["order_id"].as_str().unwrap();
                    let lookup = format!("/portfolio/orders/{venue}");
                    let lookup = replies
                        .requests
                        .iter()
                        .position(|(target, status)| {
                            target.split('?').next() == Some(lookup.as_str()) && *status == 404
                        })
                        .expect("orphan fill must trigger direct lookup");

                    for path in ["/portfolio/orders?", "/historical/orders?"] {
                        assert!(
                            replies.requests[lookup + 1..]
                                .iter()
                                .any(|(target, status)| {
                                    target.starts_with(path)
                                        && target.contains(&format!("ticker={}", instrument.symbol))
                                        && *status == 200
                                }),
                            "missing ticker fallback after direct lookup: {path}"
                        );
                    }
                } else if case == "missing_fill_id" {
                    assert_eq!(error.to_string(), "parse error: missing fill identity");
                } else {
                    assert!(error.to_string().contains("403"), "{error:#}");
                }

                assert_eq!(fixture.drain(0, 0), 0);
                fixture.held(&[true]);

                {
                    let mut replies = fixture.replies.lock().unwrap();
                    replies.order = None;
                    replies.fill = None;
                    replies.fail_positions = false;
                }

                let order = fixture.cache.borrow().order_owned(&fixture.id()).unwrap();
                fixture.private.state.lock().unwrap().restore(order);
                fixture.notice();
                let outcome = fixture
                    .private
                    .recover(&mut receiver, &token, &mut None)
                    .await
                    .unwrap();
                let qualifies = case == "unrelated_orphan_fill";
                fixture.drain(usize::from(qualifies), usize::from(qualifies));
                fixture.held(&[!qualifies]);
                assert_eq!(fixture.private.ready.load(Ordering::Acquire), qualifies);

                if qualifies {
                    assert!(matches!(outcome, RecoveryOutcome::Complete));
                    fixture.notice();
                    assert!(matches!(
                        fixture
                            .private
                            .recover(&mut receiver, &token, &mut None)
                            .await
                            .unwrap(),
                        RecoveryOutcome::Complete
                    ));
                    assert_eq!(fixture.drain(0, 1), 1);
                    fixture.held(&[false]);
                    assert!(fixture.private.ready.load(Ordering::Acquire));
                    assert_eq!(
                        fixture
                            .cache
                            .borrow()
                            .orders(None, None, None, None, None)
                            .len(),
                        1
                    );
                } else {
                    assert!(matches!(outcome, RecoveryOutcome::Incomplete(error)
                        if format!("{error:#}").contains("REST recovery lacks a notified order")));
                }

                return;
            }

            if case == "closing_error" {
                assert!(prepared.err().unwrap().to_string().contains("403"));
                assert_eq!(fixture.drain(0, 0), 0);
                fixture.held(&[true]);
                return;
            }

            let prepared = prepared.unwrap();

            if case == "filtered_order" {
                assert!(prepared.collected.snapshot.orders.is_empty());
            }

            if case == "filtered_fill" {
                assert!(prepared.collected.snapshot.fills.is_empty());
            }

            if matches!(
                case,
                "settlement_unresolved" | "settlement_pending_create" | "queued_after_preparation"
            ) {
                assert_eq!(prepared.settlements.len(), 1);
            }

            if case == "incomplete_fills" {
                assert!(prepared.orders.incomplete_fills);
            }

            if case == "unmapped" {
                assert_eq!(prepared.orders.plans.len(), 1);
                assert!(!prepared.orders.plans[0].mapped);
            }

            if case == "changed_connection" {
                assert!(
                    fixture
                        .private
                        .cross_routing_boundary(&receiver, prepared.epoch)
                );
                fixture.private.ws_client.stop().await.unwrap();
                assert!(
                    !fixture
                        .private
                        .cross_routing_boundary(&receiver, prepared.epoch)
                );
            }

            if case == "queued_after_preparation" {
                assert!(
                    fixture
                        .private
                        .cross_routing_boundary(&receiver, prepared.epoch)
                );
                sender.send(fill_notice(&fixture, fixture.venue())).unwrap();
            }

            if case == "order_send_failure" {
                send_failure(&mut fixture, prepared, &mut receiver, &token).await;
                return;
            }

            let ts_event = prepared.collected.ts_event;
            let result = fixture
                .private
                .complete_recovery(prepared, &receiver, &token, &mut None);

            if case == "unmapped" {
                assert!(matches!(result.unwrap(), RecoveryOutcome::Incomplete(_)));

                let ExecutionEvent::Order(event @ OrderEventAny::Accepted(_)) =
                    fixture.output.try_recv().unwrap()
                else {
                    panic!("ordinary unmapped plan did not confirm venue identity");
                };

                let order = fixture.cache.borrow_mut().update_order(&event).unwrap();
                assert_eq!(
                    order.client_order_id(),
                    fixture.submitted[1].client_order_id()
                );
                assert_eq!(fixture.drain_at(0, 0, Some(ts_event)), 1);
                let state = fixture.private.state.lock().unwrap();
                assert_eq!(
                    state.orders[&fixture.id()].order.status(),
                    OrderStatus::Submitted
                );
                assert_eq!(
                    state.ledger.client_reservation(fixture.id()),
                    Some(Decimal::new(75, 2))
                );
                assert_eq!(
                    state.ledger.balance().unwrap().locked.as_decimal(),
                    Decimal::new(150, 2)
                );
                return;
            }

            if case == "queued_after_preparation" {
                assert_eq!(fixture.drain_at(0, 0, Some(ts_event)), 1);
                assert!(matches!(result.unwrap(), RecoveryOutcome::Incomplete(_)));
                fixture
                    .private
                    .check_preparation(&mut receiver, &mut RecoveryNotices::default(), Ok(()))
                    .unwrap();
                assert!(receiver.is_empty());
                drop(sender);
                assert!(!fixture.private.cross_routing_boundary(
                    &receiver,
                    fixture.private.ws_client.connection_epoch().unwrap()
                ));
                assert_eq!(fixture.drain(0, 0), 0);
                fixture.held(&[true]);
                assert!(!fixture.private.ready.load(Ordering::Acquire));
                let state = fixture.private.state.lock().unwrap();
                assert_eq!(state.epoch, None);
                assert!(!state.barrier.lock().unwrap().sealed(instrument));
                return;
            }

            match case {
                "clean" => {
                    assert!(matches!(result.unwrap(), RecoveryOutcome::Complete));

                    {
                        let state = fixture.private.state.lock().unwrap();
                        let barrier = state.barrier.lock().unwrap();

                        for order in &fixture.submitted {
                            let id = order.client_order_id();
                            assert!(
                                barrier
                                    .cross_conflicts(id, VenueOrderId::new(format!("venue-{id}")))
                            );
                        }
                    }

                    assert_eq!(fixture.drain(2, 1), 1);
                    fixture.held(&[false, false]);
                }
                "admission_during_read" | "admission_during_opening" => {
                    assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains("reports were admitted")
                    );
                    assert_eq!(fixture.drain(0, 0), 0);
                    fixture.held(&[true]);
                }
                "settlement_unresolved" | "settlement_pending_create" => {
                    assert_eq!(
                        result.unwrap_err().to_string(),
                        "settlement has unresolved orders"
                    );
                    assert_eq!(fixture.drain(0, 0), 0);
                    fixture.held(&[true, true]);
                    let state = fixture.private.state.lock().unwrap();
                    assert_eq!(state.positions[&instrument], Decimal::new(25, 2));
                    assert!(!state.barrier.lock().unwrap().sealed(instrument));
                    assert!(state.has_market_notice(instrument));
                }
                "changed_connection" | "positions_disagree" => {
                    assert!(result.is_err());
                    assert_eq!(fixture.drain(0, 0), 0);
                    fixture.held(&[true]);
                }
                _ => {
                    assert_eq!(fixture.drain_at(0, 0, Some(ts_event)), 1);
                    assert!(matches!(result.unwrap(), RecoveryOutcome::Incomplete(_)));
                    fixture.held(if case == "incomplete_fills" {
                        &[true, true]
                    } else {
                        &[true]
                    });

                    if matches!(case, "scoping" | "definition") {
                        let result = fixture
                            .private
                            .recover(&mut receiver, &token, &mut None)
                            .await
                            .unwrap();
                        assert!(matches!(result, RecoveryOutcome::Complete), "{result:?}");
                        assert_eq!(fixture.drain(1, 1), 1);
                        fixture.held(&[false]);
                    }
                }
            }
        }

        #[rstest]
        #[case::exposed("exposed")]
        #[case::flat("flat")]
        #[case::flat_close_with_current_position("requested_flat")]
        #[case::flat_close_with_equal_time("equal")]
        #[case::flat_close_with_earlier_time("earlier")]
        #[case::flat_close_input_after_current_position("input")]
        #[case::flat_close_account_send_failure("account_error")]
        #[case::flat_close_account_send_failure_without_current_row_on_retry("no_current_on_retry")]
        #[case::closing_plan("closing_plan")]
        #[tokio::test]
        async fn post_only_cross_settles_after_rejection(#[case] case: &str) {
            let exposed = case == "exposed";
            let overlap = !matches!(case, "exposed" | "flat" | "closing_plan");
            let ordinary = case == "closing_plan";
            let account_error = matches!(case, "account_error" | "no_current_on_retry");
            let interrupted = case == "input" || account_error;
            let mut fixture = Box::pin(CrossFixture::new(1 + usize::from(ordinary))).await;
            let token = CancellationToken::new();
            activate(&fixture.private, &token);
            let instrument = fixture.submitted[0].instrument_id();
            let account = fixture.private.emitter.account_id();

            if exposed {
                restore_accounted_fill(&fixture, "prior-settled-venue".into());
            } else {
                fixture
                    .private
                    .state
                    .lock()
                    .unwrap()
                    .seed_positions([(instrument, Decimal::ZERO, UnixNanos::default())])
                    .unwrap();
            }

            let close = fixture.settle_position(if exposed { "0.25" } else { "0" });
            let (sender, mut closes) = tokio::sync::mpsc::unbounded_channel();
            let sender: EventSender<_> = sender.into();
            let barrier = Arc::clone(&fixture.private.state.lock().unwrap().barrier);
            let _registration = Registration::new(sender.clone(), &barrier);
            let mut current_ts = None;

            if overlap {
                let mut replies = fixture.replies.lock().unwrap();
                let updated = match case {
                    "equal" => replies.settlement_ts.unwrap(),
                    "earlier" => replies
                        .settlement_ts
                        .unwrap()
                        .checked_sub(jiff::SignedDuration::from_nanos(1))
                        .unwrap(),
                    _ => "2100-01-01T00:00:00Z".parse().unwrap(),
                };

                current_ts = Some(timestamp(&Field::Value(updated)).unwrap());
                let mut position = fixture.positions("0");
                position["market_positions"][0]["last_updated_ts"] = updated.to_string().into();
                replies.settled = None;
                replies.positions = Some(position);
            }

            if !exposed {
                assert!(!publish_close(&sender, close).unwrap());
            }

            if ordinary {
                let mut row = fixture.row("canceled");
                row["client_order_id"] = fixture.submitted[1].client_order_id().as_str().into();
                row["order_id"] = "ordinary-canceled".into();
                fixture.replies.lock().unwrap().order = Some(row);
            }

            fixture.private.notice(&fixture.wire[0], None).unwrap();
            fixture.assert_retained_crosses(&[0]);
            let (input, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let prepared = fixture
                .private
                .prepare_recovery(&mut receiver)
                .await
                .unwrap();

            {
                let state = fixture.private.state.lock().unwrap();
                let snapshot = &prepared.collected.snapshot;
                assert!(snapshot.fills.is_empty());
                assert_eq!(snapshot.orders.len(), usize::from(ordinary));
                assert!(
                    snapshot
                        .orders
                        .iter()
                        .all(|row| row.client_order_id != fixture.id().as_str()
                            && row.order_id != fixture.venue().as_str())
                );
                assert_eq!(
                    state
                        .cross_candidates(
                            prepared.reject_through,
                            account,
                            &prepared.collected.sources,
                            snapshot,
                            &prepared.orders.plans
                        )
                        .iter()
                        .map(|candidate| candidate.client)
                        .collect::<Vec<_>>(),
                    [fixture.id()]
                );
                assert_eq!(
                    state
                        .orders
                        .values()
                        .filter(|context| !context.order.is_closed())
                        .count(),
                    1 + usize::from(ordinary)
                );
            }

            assert_eq!(prepared.settlements.len(), 1);
            assert_eq!(prepared.settlements[0].ts_event, close.ts_event);
            let ts_init = prepared.collected.snapshot.ts_init;
            let ts_event = prepared.collected.ts_event;
            let epoch = prepared.epoch;

            let rejection = if interrupted {
                let (order_send, order_entered) = hold_next_send(&mut fixture.output);
                let private = &fixture.private;
                let output = &mut fixture.output;
                let message = private_message(fixture.wire[0].clone());

                let (rejection, result) = std::thread::scope(|scope| {
                    let worker = scope.spawn(|| {
                        private.complete_recovery(prepared, &receiver, &token, &mut None)
                    });

                    order_entered.recv_timeout(Duration::from_secs(5)).unwrap();
                    let rejection = output.try_recv().unwrap();
                    let (position_send, position_entered) = hold_next_send(output);
                    order_send.release.store(true, Ordering::Release);
                    position_entered
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();

                    if account_error {
                        output.close();
                    } else {
                        input.send(message).unwrap();
                    }

                    position_send.release.store(true, Ordering::Release);
                    let result = worker.join().unwrap();
                    assert!(!position_send.timed_out.load(Ordering::Acquire));
                    (rejection, result)
                });

                assert!(!order_send.timed_out.load(Ordering::Acquire));

                if account_error {
                    assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains("Failed to send account state")
                    );
                } else {
                    assert!(matches!(result.unwrap(), RecoveryOutcome::Incomplete(e)
                        if e.to_string().contains("private execution input changed")));
                }

                rejection
            } else {
                assert!(matches!(
                    fixture
                        .private
                        .complete_recovery(prepared, &receiver, &token, &mut None)
                        .unwrap(),
                    RecoveryOutcome::Complete
                ));

                if ordinary {
                    fixture.apply_ordinary_cancel(fixture.submitted[1].client_order_id());
                }

                fixture.output.try_recv().unwrap()
            };

            {
                let state = fixture.private.state.lock().unwrap();
                assert_eq!(state.positions[&instrument], Decimal::ZERO);
                assert!(!state.has_market_notice(instrument));
                assert_eq!(state.epoch, (!interrupted).then_some(epoch));
                assert_eq!(fixture.private.ready.load(Ordering::Acquire), !interrupted);
                let mut barrier = barrier.lock().unwrap();
                assert!(barrier.sealed(instrument));
                assert!(barrier.cross_conflicts(fixture.id(), fixture.venue()));
                barrier.observe(&fixture.cache.borrow(), account);
            }

            assert!(!publish_close(&sender, close).unwrap());
            assert!(closes.is_empty());

            let ExecutionEvent::Order(rejection) = rejection else {
                panic!("expected rejection before settlement position and balance");
            };

            assert_eq!(rejection.client_order_id(), fixture.id());
            fixture.apply_rejection(rejection);

            if let Some(expected_ts) = exposed.then_some(close.ts_event).or(current_ts) {
                fixture.apply_flat_report(expected_ts, ts_init);
            }

            assert_eq!(fixture.output.len(), usize::from(!account_error));
            assert_eq!(
                fixture.drain_at(0, usize::from(!interrupted), Some(ts_event)),
                usize::from(!account_error)
            );
            fixture.held(&[false]);

            {
                let cache = fixture.cache.borrow();
                let net = cache
                    .positions_open(None, Some(&instrument), None, Some(&account), None)
                    .iter()
                    .map(|position| position.signed_decimal_qty())
                    .sum::<Decimal>();
                assert_eq!(
                    net,
                    if exposed {
                        Decimal::new(25, 2)
                    } else {
                        Decimal::ZERO
                    }
                );
            }

            if interrupted {
                barrier
                    .lock()
                    .unwrap()
                    .observe(&fixture.cache.borrow(), account);
                assert!(!publish_close(&sender, close).unwrap());
                assert!(closes.is_empty());
            }

            if case == "input" {
                let KalshiWsEvent::Message { message, .. } = receiver.try_recv().unwrap() else {
                    panic!("queued private input was lost");
                };

                fixture.private.notice(&message, None).unwrap();
            }

            if account_error {
                let (output, events) = tokio::sync::mpsc::unbounded_channel();
                fixture.private.emitter.set_sender(output);
                fixture.output = events;
            }

            if case == "no_current_on_retry" {
                fixture.replies.lock().unwrap().positions = None;
                current_ts = None;
            }

            let replay = fixture
                .private
                .prepare_recovery(&mut receiver)
                .await
                .unwrap();
            assert_eq!(replay.settlements.len(), 1);
            assert_eq!(replay.settlements[0].ts_event, close.ts_event);
            let ts_init = replay.collected.snapshot.ts_init;
            let ts_event = replay.collected.ts_event;
            let epoch = replay.epoch;
            assert!(matches!(
                fixture
                    .private
                    .complete_recovery(replay, &receiver, &token, &mut None)
                    .unwrap(),
                RecoveryOutcome::Complete
            ));
            assert_eq!(fixture.private.state.lock().unwrap().epoch, Some(epoch));
            assert!(fixture.private.ready.load(Ordering::Acquire));
            assert!(!publish_close(&sender, close).unwrap());
            assert!(closes.is_empty());

            if let Some(expected_ts) = current_ts {
                fixture.apply_flat_report(expected_ts, ts_init);
            }

            assert_eq!(fixture.output.len(), 1);
            assert_eq!(fixture.drain_at(0, 1, Some(ts_event)), 1);
            fixture.held(&[false]);
            barrier
                .lock()
                .unwrap()
                .observe(&fixture.cache.borrow(), account);
            assert!(publish_close(&sender, close).unwrap());
            assert!(
                matches!(closes.try_recv().unwrap(), DataEvent::Data(Data::InstrumentClose(actual)) if actual == close)
            );
            assert_eq!(fixture.drain(0, 0), 0);
        }

        #[rstest]
        #[case::incomplete_notice("incomplete_notice", "settlement has unresolved orders", 0)]
        #[case::uncovered_notice("uncovered_notice", "settlement has unresolved orders", 0)]
        #[case::external_resting("external_resting", "settlement has unresolved orders", 0)]
        #[case::blocked_barrier("blocked_barrier", "settlement has unresolved orders", 0)]
        #[case::signature("signature", "settlement signature changed", 0)]
        #[case::preview("preview", "settlement precedes collected execution evidence", 0)]
        #[case::invalid_ledger("invalid_ledger", "negative Kalshi balance", 0)]
        #[case::missing_definition(
            "missing_definition",
            "settlement instrument definition missing",
            1
        )]
        #[case::closed_private(
            "closed_private",
            "private connection changed before post-only cross publication",
            1
        )]
        #[case::first_send_fails("first_send_fails", "Failed to send order event", 0)]
        #[tokio::test]
        async fn post_only_cross_settlement_keeps_unrouted_holds(
            #[case] case: &str,
            #[case] error: &str,
            #[case] accounts: usize,
        ) {
            let mut fixture = Box::pin(CrossFixture::new(1)).await;
            let token = CancellationToken::new();
            activate(&fixture.private, &token);
            restore_accounted_fill(&fixture, "prior-settled-venue".into());
            let close = fixture.settle_position("0.25");
            let instrument = close.instrument_id;
            fixture.replies.lock().unwrap().cash = Some("10.1001");

            if case == "incomplete_notice" {
                let mut wire = cross_wire(&fixture.submitted[0], fixture.venue().as_str());
                wire["msg"].as_object_mut().unwrap().remove("book_side");
                fixture
                    .private
                    .notice(&serde_json::from_value(wire).unwrap(), None)
                    .unwrap();
            } else {
                fixture.notice();
            }

            if case == "uncovered_notice" {
                let KalshiWsEvent::Message { message, .. } =
                    fill_notice(&fixture, "uncovered-fill-venue".into())
                else {
                    unreachable!();
                };

                fixture.private.notice(&message, None).unwrap();
            }

            if case == "external_resting" {
                let mut row = fixture.row("resting");
                row["order_id"] = "external-resting-venue".into();
                row["client_order_id"] = "".into();
                fixture.replies.lock().unwrap().order = Some(row);
            }

            let (input, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let mut prepared = fixture
                .private
                .prepare_recovery(&mut receiver)
                .await
                .unwrap();
            assert_eq!(prepared.settlements.len(), 1);

            if case == "external_resting" {
                assert_eq!(prepared.orders.plans.len(), 1);
                let plan = &prepared.orders.plans[0];
                assert!(plan.mapped && plan.is_open());
                assert!(
                    !fixture
                        .private
                        .state
                        .lock()
                        .unwrap()
                        .orders
                        .contains_key(&ClientOrderId::from("external-resting-venue"))
                );
            }

            let barrier = Arc::clone(&fixture.private.state.lock().unwrap().barrier);
            let (sender, _closes) = tokio::sync::mpsc::unbounded_channel();
            let sender: EventSender<_> = sender.into();
            let _registration = Registration::new(sender.clone(), &barrier);
            let mut input = Some(input);

            match case {
                "blocked_barrier" => barrier.lock().unwrap().block(),
                "signature" => {
                    let conflicting = InstrumentClose {
                        close_price: Price::from("0.50"),
                        ..close
                    };

                    assert!(!publish_close(&sender, conflicting).unwrap());
                }
                "preview" => prepared.settlements[0].ts_event = UnixNanos::default(),
                "invalid_ledger" => prepared.collected.balance = Decimal::NEGATIVE_ONE,
                "missing_definition" => {
                    fixture
                        .private
                        .definitions
                        .write()
                        .unwrap()
                        .remove(&instrument)
                        .unwrap();
                }
                "closed_private" => drop(input.take()),
                "first_send_fails" => fixture.output.close(),
                _ => (),
            }

            let ts_event = prepared.collected.ts_event;
            let start = fixture.private.state.lock().unwrap().start;
            let result = fixture
                .private
                .complete_recovery(prepared, &receiver, &token, &mut None);
            let actual = result.unwrap_err().to_string();
            assert!(actual.contains(error), "{actual}");
            assert_eq!(fixture.drain_at(0, 0, Some(ts_event)), accounts);
            assert_eq!(fixture.drain(0, 0), 0);
            let state = fixture.private.state.lock().unwrap();
            assert_eq!(state.positions[&instrument], Decimal::new(25, 2));
            assert!(!barrier.lock().unwrap().sealed(instrument));
            assert_eq!(state.epoch, None);
            assert_eq!(state.start, start);
            assert!(state.has_market_notice(instrument));
            assert_eq!(
                state.orders[&fixture.id()].order.status(),
                OrderStatus::Submitted
            );
            assert_eq!(
                state.ledger.client_reservation(fixture.id()),
                Some(Decimal::new(75, 2))
            );
            let balance = state.ledger.balance().unwrap();
            let refreshed = accounts == 1 || case == "first_send_fails";
            let total = Decimal::new(if refreshed { 101_001 } else { 100_001 }, 4);
            assert_eq!(balance.total.as_decimal(), total);
            assert_eq!(balance.locked.as_decimal(), Decimal::new(75, 2));
            assert_eq!(balance.free.as_decimal(), total - Decimal::new(75, 2));
            assert!(!fixture.private.ready.load(Ordering::Acquire));
        }

        #[tokio::test]
        async fn post_only_cross_shutdown_live_token_interval() {
            tokio::time::timeout(
                Duration::from_secs(15),
                Box::pin(stop_after_preparation("interval")),
            )
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn post_only_cross_shutdown_signal_does_not_wait_for_private_state() {
            let fixture = Box::pin(CrossFixture::new(1)).await;
            let mut client = fixture.client();
            let token = client.session_tasks.cancellation_token();
            activate(&fixture.private, &token);
            let (signaled, wait) = std::sync::mpsc::sync_channel(1);
            let state = fixture.private.state.lock().unwrap();
            std::thread::scope(|scope| {
                let group = &client.session_tasks;

                scope.spawn(move || {
                    group.begin_shutdown();
                    signaled.send(()).unwrap();
                });

                let result = wait.recv_timeout(Duration::from_secs(5));
                assert!(!state.generation_allows_recovery(&token));
                drop(state);
                result.expect("cancellation did not return while private state was held");
            });

            client.stop_session();
            assert!(
                fixture
                    .private
                    .state
                    .lock()
                    .unwrap()
                    .recovery_registration
                    .is_none()
            );
        }

        async fn stop_after_preparation(stop: &str) {
            let mut fixture = Box::pin(CrossFixture::new(1)).await;
            let mut client = fixture.client();
            let token = client.session_tasks.cancellation_token();
            let (_sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            let mut owner = fixture.private.own_receiver(receiver).unwrap();
            activate(&fixture.private, &token);
            let receiver = owner.receivers.back_mut().unwrap();
            assert!(matches!(
                fixture
                    .private
                    .recover(receiver, &token, &mut None)
                    .await
                    .unwrap(),
                RecoveryOutcome::Complete
            ));
            assert_eq!(fixture.drain(0, 1), 1);

            if stop == "zero" {
                fixture.replies.lock().unwrap().cash = Some("10.1001");
            } else {
                fixture.notice();
            }

            let receiver = owner.receivers.back_mut().unwrap();
            let prepared = fixture.private.prepare_recovery(receiver).await.unwrap();
            let start = fixture.private.state.lock().unwrap().start;
            assert!(
                fixture
                    .private
                    .cross_routing_boundary(receiver, prepared.epoch)
            );
            let (startup, mut started) = tokio::sync::oneshot::channel();
            let mut startup = Some(startup);

            match stop {
                "interval" => {
                    client
                        .private
                        .lock()
                        .unwrap()
                        .retire_recovery(Some(&token), &client.ready);
                    assert!(!token.is_cancelled());
                }
                "rollback" => {
                    drop(client.recovery_guard(token.clone()));
                    assert!(token.is_cancelled());
                }
                "group_drop" => {
                    drop(std::mem::take(&mut client.session_tasks));
                    assert!(token.is_cancelled());
                    assert!(
                        !client
                            .private
                            .lock()
                            .unwrap()
                            .generation_allows_recovery(&token)
                    );
                    client
                        .private
                        .lock()
                        .unwrap()
                        .retire_recovery(Some(&token), &client.ready);
                }
                "owner_drop" => {
                    drop(client);
                    assert!(token.is_cancelled());
                }
                _ => {
                    client.stop().unwrap();
                    assert!(token.is_cancelled());
                }
            }

            assert!(
                fixture
                    .private
                    .cross_routing_boundary(receiver, prepared.epoch)
            );
            let result =
                fixture
                    .private
                    .complete_recovery(prepared, receiver, &token, &mut startup);
            assert_eq!(fixture.drain(0, 0), 0);
            fixture.held(&[true]);
            assert!(matches!(result.unwrap(), RecoveryOutcome::Incomplete(_)));
            assert_eq!(fixture.private.state.lock().unwrap().start, start);
            assert_eq!(fixture.private.state.lock().unwrap().epoch, None);
            assert!(!fixture.private.ready.load(Ordering::Acquire));
            assert!(matches!(
                started.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));

            if stop == "interval" {
                token.cancel();
            }
        }

        struct HeldSend {
            entered: std::sync::mpsc::SyncSender<()>,
            release: AtomicBool,
            timed_out: AtomicBool,
        }

        impl Wake for HeldSend {
            fn wake(self: Arc<Self>) {
                self.entered.send(()).unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(5);

                loop {
                    if self.release.load(Ordering::Acquire) {
                        break;
                    }

                    if std::time::Instant::now() >= deadline {
                        self.timed_out.store(true, Ordering::Release);
                        break;
                    }

                    std::thread::yield_now();
                }
            }
        }

        fn hold_next_send(output: &mut Output) -> (Arc<HeldSend>, std::sync::mpsc::Receiver<()>) {
            let (entered, waiting) = std::sync::mpsc::sync_channel(1);

            let hold = Arc::new(HeldSend {
                entered,
                release: AtomicBool::new(false),
                timed_out: AtomicBool::new(false),
            });

            let waker = Waker::from(Arc::clone(&hold));
            assert!(matches!(
                output.poll_recv(&mut TaskContext::from_waker(&waker)),
                Poll::Pending
            ));
            (hold, waiting)
        }

        #[rstest]
        #[case::with_cross(true, false)]
        #[case::without_cross(false, false)]
        #[case::signature_during_ordinary_send(true, true)]
        #[tokio::test]
        async fn interrupted_ordinary_plan_publishes_applied_balance(
            #[case] has_cross: bool,
            #[case] conflicting_close: bool,
        ) {
            let mut fixture = Box::pin(CrossFixture::new(1 + usize::from(has_cross))).await;
            let client = fixture.client();
            let token = client.session_tasks.cancellation_token();
            activate(&fixture.private, &token);

            if has_cross {
                fixture.private.notice(&fixture.wire[0], None).unwrap();
            }

            let close = conflicting_close.then(|| {
                restore_accounted_fill(&fixture, "prior-settled-venue".into());

                InstrumentClose {
                    close_price: Price::from("0.50"),
                    ..fixture.settle_position("0.25")
                }
            });

            let (sender, _closes) = tokio::sync::mpsc::unbounded_channel();
            let sender: EventSender<_> = sender.into();
            let barrier = Arc::clone(&fixture.private.state.lock().unwrap().barrier);
            let _registration = Registration::new(sender.clone(), &barrier);
            let ordinary = fixture.submitted.last().unwrap().client_order_id();
            let mut row = fixture.row("canceled");
            row["client_order_id"] = ordinary.as_str().into();
            row["order_id"] = "ordinary-canceled".into();
            fixture.replies.lock().unwrap().order = Some(row);
            let (_sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let prepared = fixture
                .private
                .prepare_recovery(&mut receiver)
                .await
                .unwrap();
            let ts_event = prepared.collected.ts_event;
            let start = fixture.private.state.lock().unwrap().start;
            let (hold, entered) = hold_next_send(&mut fixture.output);

            let result = std::thread::scope(|scope| {
                let private = &fixture.private;

                let worker = scope
                    .spawn(|| private.complete_recovery(prepared, &receiver, &token, &mut None));
                entered.recv_timeout(Duration::from_secs(5)).unwrap();

                if let Some(close) = close {
                    assert!(!publish_close(&sender, close).unwrap());
                } else {
                    token.cancel();
                }

                hold.release.store(true, Ordering::Release);
                worker.join().unwrap()
            });

            assert!(!hold.timed_out.load(Ordering::Acquire));

            if conflicting_close {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "settlement signature changed"
                );
                assert!(
                    !barrier
                        .lock()
                        .unwrap()
                        .sealed(fixture.submitted[0].instrument_id())
                );
            } else {
                assert!(matches!(result.unwrap(), RecoveryOutcome::Incomplete(_)));
            }

            fixture.apply_ordinary_cancel(ordinary);
            assert_eq!(fixture.drain_at(0, 0, Some(ts_event)), 1);
            assert_eq!(fixture.drain(0, 0), 0);
            fixture.held(if has_cross { &[true] } else { &[] });
            let state = fixture.private.state.lock().unwrap();
            assert_eq!(
                state.orders[&ordinary].order.status(),
                OrderStatus::Canceled
            );
            assert_eq!(state.ledger.client_reservation(ordinary), None);
            assert_eq!(state.start, start);
            assert_eq!(state.epoch, None);
            assert!(!fixture.private.ready.load(Ordering::Acquire));

            let locked = if has_cross {
                Decimal::new(75, 2)
            } else {
                Decimal::ZERO
            };

            let balance = state.ledger.balance().unwrap();
            assert_eq!(balance.locked.as_decimal(), locked);
            assert_eq!(balance.free.as_decimal(), Decimal::new(100_001, 4) - locked);
        }

        #[tokio::test]
        async fn interrupted_warm_position_pass_revokes_the_account_session() {
            let mut fixture = Box::pin(CrossFixture::new(1)).await;
            restore_accounted_fill(&fixture, "current-open-venue".into());
            let client = fixture.client();
            let token = client.session_tasks.cancellation_token();
            activate(&fixture.private, &token);
            let (_sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            assert!(matches!(
                fixture
                    .private
                    .recover(&mut receiver, &token, &mut None)
                    .await
                    .unwrap(),
                RecoveryOutcome::Complete
            ));
            assert_eq!(fixture.drain(0, 1), 1);
            assert!(fixture.private.ready.load(Ordering::Acquire));
            let prior_session = fixture.private.state.lock().unwrap().session.clone();
            fixture.replies.lock().unwrap().cash = Some("10.1001");

            let prepared = fixture
                .private
                .prepare_recovery(&mut receiver)
                .await
                .unwrap();
            let ts_event = prepared.collected.ts_event;
            assert!(!prepared.collected.cash_changed);
            assert!(prepared.orders.plans.is_empty());
            assert_eq!(prepared.collected.snapshot.positions.len(), 1);
            assert_eq!(
                fixture.private.state.lock().unwrap().epoch,
                Some(prepared.epoch)
            );
            let (hold, entered) = hold_next_send(&mut fixture.output);
            let (startup, mut started) = tokio::sync::oneshot::channel();
            let mut startup = Some(startup);

            let result = std::thread::scope(|scope| {
                let private = &fixture.private;
                let receiver = &receiver;
                let token = &token;
                let startup = &mut startup;

                let worker = scope
                    .spawn(move || private.complete_recovery(prepared, receiver, token, startup));
                entered.recv_timeout(Duration::from_secs(5)).unwrap();
                token.cancel();
                hold.release.store(true, Ordering::Release);
                worker.join().unwrap()
            });

            assert!(!hold.timed_out.load(Ordering::Acquire));
            assert!(matches!(result.unwrap(), RecoveryOutcome::Incomplete(_)));

            let ExecutionEvent::Report(ExecutionReport::Position(report)) =
                fixture.output.try_recv().unwrap()
            else {
                panic!("expected the ordinary position report before the unmarked balance");
            };

            assert_eq!(report.signed_decimal_qty, Decimal::new(25, 2));
            AsyncRunner::handle_exec_event(ExecutionEvent::Report(ExecutionReport::Position(
                report,
            )));
            assert_eq!(fixture.drain_at(0, 0, Some(ts_event)), 1);
            assert_eq!(fixture.drain(0, 0), 0);
            let state = fixture.private.state.lock().unwrap();
            assert_ne!(state.session, prior_session);
            assert_eq!(state.epoch, None);
            assert!(!fixture.private.ready.load(Ordering::Acquire));
            assert!(startup.is_some());
            assert!(matches!(
                started.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
            let balance = state.ledger.balance().unwrap();
            assert_eq!(balance.total.as_decimal(), Decimal::new(101_001, 4));
            assert_eq!(balance.locked.as_decimal(), Decimal::new(75, 2));
            assert_eq!(balance.free.as_decimal(), Decimal::new(93_501, 4));
            assert_eq!(
                state.orders[&fixture.id()].order.status(),
                OrderStatus::Submitted
            );
        }

        async fn cancel_during_route(count: usize) {
            let mut fixture = Box::pin(CrossFixture::new(count.max(1))).await;
            let mut client = fixture.client();
            let token = client.session_tasks.cancellation_token();
            let (_sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            activate(&fixture.private, &token);

            if count > 0 {
                fixture.notice();
            }

            let prepared = fixture
                .private
                .prepare_recovery(&mut receiver)
                .await
                .unwrap();
            let start = fixture.private.state.lock().unwrap().start;
            let (hold, entered) = hold_next_send(&mut fixture.output);
            let (startup, mut started) = tokio::sync::oneshot::channel();
            let mut startup = Some(startup);

            let (result, shutdown_hold, shutdown_receipt) = std::thread::scope(|scope| {
                let private = &fixture.private;
                let token = &token;
                let startup = &mut startup;
                let receiver = &receiver;

                let worker = scope
                    .spawn(move || private.complete_recovery(prepared, receiver, token, startup));
                entered.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(matches!(
                    fixture.private.state.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));

                // A worker can observe cancellation even while the owner waits for this send
                scope.spawn(|| {
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    while !token.is_cancelled() && std::time::Instant::now() < deadline {
                        std::thread::yield_now();
                    }

                    hold.release.store(true, Ordering::Release);
                    assert!(token.is_cancelled());
                });

                client.stop_session();

                let observation = fixture.private.state.try_lock().ok().map(|state| {
                    let hold = state.ledger.client_reservation(fixture.id());
                    let receipt = state
                        .barrier
                        .lock()
                        .unwrap()
                        .cross_conflicts(fixture.id(), fixture.venue());
                    (hold, receipt)
                });

                let result = worker.join().unwrap();
                assert!(!hold.timed_out.load(Ordering::Acquire));
                let (reservation, receipt) = observation
                    .expect("shutdown returned before recovery relinquished private state");
                (result, reservation, receipt)
            });

            if count == 0 {
                assert!(matches!(result.unwrap(), RecoveryOutcome::Complete));
                assert_eq!(fixture.drain(0, 1), 1);
                fixture.held(&[true]);
                assert_eq!(shutdown_hold, Some(Decimal::new(75, 2)));
                assert!(!shutdown_receipt);
                assert!(startup.is_none());
                started.try_recv().unwrap().unwrap();
            } else {
                assert_eq!(fixture.drain(1, 0), 1);
                assert!(matches!(
                    started.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                ));
                assert_eq!(shutdown_hold, None);
                assert!(shutdown_receipt);
                assert!(matches!(result.unwrap(), RecoveryOutcome::Incomplete(_)));
                fixture.held(if count == 2 { &[false, true] } else { &[false] });
                assert_eq!(fixture.private.state.lock().unwrap().start, start);
                assert!(startup.is_some());
            }

            assert!(!fixture.private.ready.load(Ordering::Acquire));
            assert_eq!(fixture.private.state.lock().unwrap().epoch, None);
        }

        #[rstest]
        #[case::between_orders(2, false)]
        #[case::after_last_order(1, false)]
        #[case::account_channel_closed(1, true)]
        #[tokio::test]
        async fn post_only_cross_interrupted_publication(
            #[case] count: usize,
            #[case] close_output: bool,
        ) {
            let mut fixture = Box::pin(CrossFixture::new(count)).await;
            let token = CancellationToken::new();
            activate(&fixture.private, &token);
            fixture.notice();

            let close = (!close_output).then(|| {
                restore_accounted_fill(&fixture, "prior-settled-venue".into());
                fixture.settle_position("0.25")
            });

            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let mut prepared = fixture
                .private
                .prepare_recovery(&mut receiver)
                .await
                .unwrap();
            let independent = InstrumentId::from("INDEPENDENT.KALSHI");

            if let Some(close) = close {
                assert_eq!(prepared.settlements.len(), 1);
                let mut definition = fixture
                    .private
                    .instrument_definition(&close.instrument_id)
                    .unwrap();
                definition.id = independent;
                fixture
                    .private
                    .definitions
                    .write()
                    .unwrap()
                    .insert(independent, definition);
                fixture
                    .private
                    .state
                    .lock()
                    .unwrap()
                    .positions
                    .insert(independent, Decimal::ZERO);
                prepared.settlements.push(Settlement {
                    instrument_id: independent,
                    value: Decimal::ONE,
                    ts_event: close.ts_event,
                    net: None,
                });
            }

            let ts_event = prepared.collected.ts_event;
            let start = fixture.private.state.lock().unwrap().start;
            let (hold, entered) = hold_next_send(&mut fixture.output);

            let result = std::thread::scope(|scope| {
                let private = &fixture.private;

                let worker = scope
                    .spawn(|| private.complete_recovery(prepared, &receiver, &token, &mut None));
                entered.recv_timeout(Duration::from_secs(5)).unwrap();

                if close_output {
                    fixture.output.close();
                } else {
                    let message = fixture.wire[count - 1].clone();
                    sender.send(private_message(message)).unwrap();
                }

                hold.release.store(true, Ordering::Release);
                worker.join().unwrap()
            });

            assert!(!hold.timed_out.load(Ordering::Acquire));

            if close_output {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("Failed to send account state")
                );
            } else {
                assert!(matches!(result.unwrap(), RecoveryOutcome::Incomplete(_)));
            }

            assert_eq!(
                fixture.drain_at(1, 0, Some(ts_event)),
                usize::from(!close_output)
            );
            assert_eq!(fixture.drain(0, 0), 0);
            fixture.held(if count == 2 { &[false, true] } else { &[false] });

            {
                let state = fixture.private.state.lock().unwrap();
                assert_eq!(state.start, start);
                assert_eq!(state.epoch, None);

                if let Some(close) = close {
                    assert_eq!(state.positions[&close.instrument_id], Decimal::new(25, 2));
                    let barrier = state.barrier.lock().unwrap();
                    assert!(!barrier.sealed(close.instrument_id));
                    assert!(barrier.sealed(independent));
                }
            }

            assert!(!fixture.private.ready.load(Ordering::Acquire));

            if close_output {
                let (output, recovered_events) = tokio::sync::mpsc::unbounded_channel();
                fixture.private.emitter.set_sender(output);
                fixture.output = recovered_events;
            } else {
                let KalshiWsEvent::Message { message, .. } = receiver.try_recv().unwrap() else {
                    panic!("queued private input was lost");
                };

                fixture.private.notice(&message, None).unwrap();
            }

            assert!(matches!(
                fixture
                    .private
                    .recover(&mut receiver, &token, &mut None)
                    .await
                    .unwrap(),
                RecoveryOutcome::Complete
            ));

            if let Some(close) = close {
                if count == 2 {
                    let ExecutionEvent::Order(rejection) = fixture.output.try_recv().unwrap()
                    else {
                        panic!("expected remaining rejection before settlement");
                    };

                    assert_eq!(
                        rejection.client_order_id(),
                        fixture.submitted[1].client_order_id()
                    );
                    fixture.apply_rejection(rejection);
                }

                let ExecutionEvent::Report(ExecutionReport::Position(report)) =
                    fixture.output.try_recv().unwrap()
                else {
                    panic!("expected flat report on retry");
                };

                assert_eq!(report.instrument_id, close.instrument_id);
                assert_eq!(report.ts_last, close.ts_event);
                assert!(report.quantity.is_zero());
                let state = fixture.private.state.lock().unwrap();
                assert!(state.barrier.lock().unwrap().sealed(close.instrument_id));
                assert_eq!(state.positions[&close.instrument_id], Decimal::ZERO);
            }

            assert_eq!(fixture.output.len(), 1);
            assert_eq!(fixture.drain(0, 1), 1);
            fixture.held(if count == 2 {
                &[false, false]
            } else {
                &[false]
            });
        }

        #[rstest]
        #[case::small_history(1)]
        #[case::large_history(2_000)]
        #[tokio::test]
        async fn post_only_cross_empty_observer_skips_scratch(#[case] history: usize) {
            let mut fixture = Box::pin(CrossFixture::new(1)).await;
            let row = serde_json::from_value(fixture.row("canceled")).unwrap();
            let fill = serde_json::from_value(fixture.fill(fixture.venue())).unwrap();
            fixture.notice();
            let sources = Mutex::new(RecoverySources::default());
            fixture
                .private
                .observe_source(&sources, RecoverySource::Order(&row));

            {
                let mut state = fixture.private.state.lock().unwrap();
                let account = fixture.private.emitter.account_id();
                let snapshot = empty_cross_snapshot();
                assert!(
                    state
                        .cross_candidates(
                            u64::MAX,
                            account,
                            &sources.lock().unwrap(),
                            &snapshot,
                            &[]
                        )
                        .is_empty()
                );
                assert_eq!(
                    state
                        .cross_candidates(
                            u64::MAX,
                            account,
                            &RecoverySources::default(),
                            &snapshot,
                            &[]
                        )
                        .len(),
                    1
                );

                state.resolve_single_create(&fixture.submitted[0], true);

                for index in 0..history {
                    let mut order = OrderTestBuilder::new(OrderType::Limit)
                        .instrument_id(fixture.submitted[0].instrument_id())
                        .client_order_id(ClientOrderId::new(format!("closed-{index}")))
                        .quantity(Quantity::from("1.25"))
                        .price(Price::from("0.60"))
                        .build();
                    state
                        .deny_submission(&mut order, "fixture", &fixture.private.emitter, None)
                        .unwrap();
                    assert!(order.is_closed());
                }

                assert!(!state.has_single_creates());
            }

            let sources = Mutex::new(RecoverySources::default());
            let scratch = sources.lock().unwrap();
            let (finished, completion) = std::sync::mpsc::sync_channel(1);
            let private = &fixture.private;
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    private.observe_source(&sources, RecoverySource::Order(&row));
                    private.observe_source(&sources, RecoverySource::Fill(&fill));
                    finished.send(()).unwrap();
                });

                let result = completion.recv_timeout(Duration::from_secs(5));
                drop(scratch);
                result.expect("the empty observer attempted to lock pass evidence");
            });

            while fixture.output.try_recv().is_ok() {}
        }

        #[rstest]
        #[case::matching(true)]
        #[case::unrelated(false)]
        #[tokio::test]
        async fn post_only_cross_observes_admission_during_read(#[case] matching: bool) {
            tokio::time::timeout(Duration::from_secs(15), async {
                let mut fixture = Box::pin(CrossFixture::new(0)).await;
                let private = fixture.stream_clone();
                let token = CancellationToken::new();
                activate(&private, &token);
                let (_sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
                let (entered, release) = fixture.gate("/historical/cutoff");
                let mut prepare = Box::pin(private.prepare_recovery(&mut receiver));
                tokio::select! {
                    biased;
                    () = entered.notified() => (),
                    result = &mut prepare => panic!("recovery skipped the read gate: {:?}", result.err()),
                }
                assert!(!private.state.lock().unwrap().has_single_creates());
                let (submission, _, _) = cross_submission("admitted-during-read", false, false, true);

                {
                    let mut admit = Box::pin(fixture.admit(submission));
                    assert!(futures_util::poll!(&mut admit).is_pending());
                    assert!(private.state.lock().unwrap().has_single_creates());

                    // The serial fixture server must finish the cutoff request before serving the POST
                    release.add_permits(1);
                    admit.await;
                }

                {
                    let mut replies = fixture.replies.lock().unwrap();
                    let mut row = fixture.row("resting");
                    row["client_order_id"] = "".into();

                    if !matching {
                        row["order_id"] = "unrelated-recovery-source".into();
                    }

                    replies.order = Some(row);
                    replies.fail_positions = true;
                    replies.gate = None;
                }

                assert!(prepare.await.err().unwrap().to_string().contains("403"));

                {
                    let mut replies = fixture.replies.lock().unwrap();
                    replies.order = None;
                    replies.fail_positions = false;
                }

                fixture.notice();
                let result = private.recover(&mut receiver, &token, &mut None).await.unwrap();
                assert_eq!(matches!(result, RecoveryOutcome::Complete), !matching);
                fixture.drain(usize::from(!matching), usize::from(!matching));
                fixture.held(&[matching]);
            }).await.unwrap();
        }

        async fn send_failure(
            fixture: &mut CrossFixture,
            prepared: PreparedRecovery,
            receiver: &mut PrivateReceiver,
            token: &CancellationToken,
        ) {
            let (hold, entered) = hold_next_send(&mut fixture.output);

            let result = std::thread::scope(|scope| {
                let private = &fixture.private;
                let receiver = &*receiver;

                let worker = scope
                    .spawn(move || private.complete_recovery(prepared, receiver, token, &mut None));
                entered.recv_timeout(Duration::from_secs(5)).unwrap();
                fixture.output.close();
                hold.release.store(true, Ordering::Release);
                worker.join().unwrap()
            });

            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Failed to send order event")
            );
            assert_eq!(fixture.drain(1, 0), 0);
            fixture.held(&[false, true]);
            assert!(!fixture.private.ready.load(Ordering::Acquire));
            let (output, recovered_events) = tokio::sync::mpsc::unbounded_channel();
            fixture.private.emitter.set_sender(output);
            fixture.output = recovered_events;
            fixture.assert_retained_crosses(&[1]);
            assert!(matches!(
                fixture
                    .private
                    .recover(receiver, token, &mut None)
                    .await
                    .unwrap(),
                RecoveryOutcome::Complete
            ));
            assert_eq!(fixture.drain(1, 1), 1);
            fixture.held(&[false, false]);
            assert!(fixture.private.ready.load(Ordering::Acquire));
        }

        async fn warm_recovery() {
            let mut fixture = Box::pin(CrossFixture::new(1)).await;
            let mut client = fixture.client();
            let token = client.session_tasks.cancellation_token();
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            let mut owner = fixture.private.own_receiver(receiver).unwrap();
            activate(&fixture.private, &token);
            fixture.notice();
            let receiver = owner.receivers.back_mut().unwrap();
            let prepared = fixture.private.prepare_recovery(receiver).await.unwrap();
            let prior_notice_sequence = prepared.reject_through;
            client.stop().unwrap();
            assert!(matches!(
                fixture
                    .private
                    .complete_recovery(prepared, receiver, &token, &mut None)
                    .unwrap(),
                RecoveryOutcome::Incomplete(_)
            ));
            assert_eq!(fixture.drain(0, 0), 0);
            fixture.held(&[true]);
            fixture.assert_retained_crosses(&[0]);
            fixture
                .private
                .ws_client
                .subscribe(KalshiSubscription {
                    channel: KalshiChannel::UserOrders,
                    market_tickers: Vec::new(),
                })
                .unwrap();

            fixture.private.ws_client.connect_private().await.unwrap();

            let KalshiWsMessage::UserOrder(notice) = &fixture.wire[0] else {
                unreachable!();
            };

            fixture
                .ws_frames
                .send(json!({"type": "user_order", "sid": 2, "msg": notice.msg}))
                .unwrap();

            loop {
                let event = fixture.transport_events.recv().await.unwrap();

                if let KalshiWsEvent::Message {
                    message: KalshiWsMessage::UserOrder(decoded),
                    ..
                } = &event
                {
                    assert_eq!(decoded.msg, notice.msg);
                    sender.send(event).unwrap();
                    break;
                }
            }

            drop(owner);
            client.finish_shutdown().await.unwrap();
            client.session_tasks.start_generation().unwrap();
            client.command_tasks.start_generation().unwrap();
            client.restore_cache().unwrap();
            let replacement = client.session_tasks.cancellation_token();
            assert!(token.is_cancelled());
            assert!(!replacement.is_cancelled());
            assert_ne!(token, replacement);
            fixture.reconnect_transport().await;
            let (_sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            let mut owner = fixture.private.own_receiver(receiver).unwrap();
            activate(&fixture.private, &replacement);
            client.recovery_guard(replacement.clone()).disarm();
            let sibling = client.session_tasks.cancellation_token();

            {
                let mut state = fixture.private.state.lock().unwrap();
                state.retire_recovery(Some(&token), &fixture.private.ready);
                assert!(state.generation_allows_recovery(&replacement));
                assert!(!state.generation_allows_recovery(&sibling));
                assert!(!state.generation_allows_recovery(&token));
            }

            let before = fixture.private.state.lock().unwrap().session.clone();
            fixture.assert_retained_crosses(&[0]);
            assert_eq!(owner.receivers.len(), 2);
            owner.drain(&fixture.private, 1).await;
            assert_ne!(fixture.private.state.lock().unwrap().session, before);
            assert_eq!(owner.receivers.len(), 1);
            fixture.held(&[true]);
            let receiver = owner.receivers.back_mut().unwrap();
            let prepared = fixture.private.prepare_recovery(receiver).await.unwrap();
            assert!(prepared.reject_through > prior_notice_sequence);

            // The failed route leaves the refreshed reservation and original notice observable.
            fixture.output.close();
            let failure = fixture
                .private
                .complete_recovery(prepared, receiver, &replacement, &mut None)
                .unwrap_err();
            assert!(failure.to_string().contains("Failed to send order event"));
            fixture.held(&[true]);
            fixture.assert_retained_crosses(&[0]);
            assert!(!fixture.private.ready.load(Ordering::Acquire));
            let (output, events) = tokio::sync::mpsc::unbounded_channel();
            fixture.private.emitter.set_sender(output);
            fixture.output = events;

            let (startup, mut started) = tokio::sync::oneshot::channel();
            let prepared = fixture.private.prepare_recovery(receiver).await.unwrap();
            let recovery = fixture
                .private
                .complete_recovery(prepared, receiver, &replacement, &mut Some(startup))
                .unwrap();
            assert!(matches!(recovery, RecoveryOutcome::Complete));
            started.try_recv().unwrap().unwrap();
            assert_eq!(fixture.drain(1, 1), 1);
            fixture.held(&[false]);
            assert!(fixture.private.ready.load(Ordering::Acquire));
            fixture.notice();
            assert!(matches!(
                fixture
                    .private
                    .recover(receiver, &replacement, &mut None)
                    .await
                    .unwrap(),
                RecoveryOutcome::Complete
            ));
            assert_eq!(fixture.drain(0, 1), 1);
            fixture.held(&[false]);
            assert!(fixture.private.ready.load(Ordering::Acquire));
        }

        async fn live_query_recovery() {
            let mut fixture = Box::pin(CrossFixture::new(1)).await;
            let mut client = fixture.client();
            let token = client.session_tasks.cancellation_token();
            activate(&fixture.private, &token);
            let (refresh, mut requests) = tokio::sync::mpsc::unbounded_channel();
            client.refresh = Some(refresh);
            client.restore_cache().unwrap();
            let order = &fixture.submitted[0];
            client
                .query_order(QueryOrder::new(
                    order.trader_id(),
                    Some(*KALSHI_CLIENT_ID),
                    order.strategy_id(),
                    order.instrument_id(),
                    order.client_order_id(),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                ))
                .unwrap();
            assert!(matches!(
                requests.try_recv(),
                Ok(PrivateStreamCommand::Refresh)
            ));
            fixture.notice();
            let (_sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            assert!(matches!(
                fixture
                    .private
                    .recover(&mut receiver, &token, &mut None)
                    .await
                    .unwrap(),
                RecoveryOutcome::Complete
            ));
            assert_eq!(fixture.drain(1, 1), 1);
            fixture.held(&[false]);
        }

        async fn construction_without_poll() {
            let fixture = Box::pin(CrossFixture::new(1)).await;

            for canceled in [true, false] {
                let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
                let group = TaskGroup::new();
                let token = group.cancellation_token();
                let private = fixture.stream_clone();
                let (_, requests) = tokio::sync::mpsc::unbounded_channel();
                let (startup, _started) = tokio::sync::oneshot::channel();

                if canceled {
                    group.begin_shutdown();
                }

                let future = private.run(receiver, requests, token, startup);
                sender
                    .send(private_message(fixture.wire[0].clone()))
                    .unwrap();
                group.begin_shutdown();
                assert!(group.spawn(future).is_err());
                let (_sender, receiver) = tokio::sync::mpsc::unbounded_channel();
                let mut owner = fixture.private.own_receiver(receiver).unwrap();
                assert_eq!(owner.receivers.len(), 2);
                let before = fixture.private.state.lock().unwrap().session.clone();
                owner.drain(&fixture.private, 1).await;
                assert_ne!(fixture.private.state.lock().unwrap().session, before);
                owner.drain(&fixture.private, 0).await;
            }
        }

        fn restore_accounted_fill(fixture: &CrossFixture, venue: VenueOrderId) {
            use nautilus_model::{
                events::{OrderAccepted, OrderFilled, OrderSubmitted},
                position::Position,
            };
            let (submission, _output, _refresh) =
                cross_submission("independent-order", false, false, true);
            let instrument = submission.definition.clone();
            let mut order = OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument.id)
                .client_order_id("independent-order".into())
                .quantity(Quantity::from("0.25"))
                .price(Price::from("0.60"))
                .side(OrderSide::Buy)
                .build();
            let account = fixture.private.emitter.account_id();
            let now = get_atomic_clock_realtime().get_time_ns();
            let client = order.client_order_id();
            let trader = order.trader_id();
            let strategy = order.strategy_id();
            let position_id = PositionId::new(format!("{}-{}", instrument.id, strategy));
            order
                .apply(OrderEventAny::Submitted(OrderSubmitted::new(
                    trader,
                    strategy,
                    instrument.id,
                    client,
                    account,
                    UUID4::new(),
                    now,
                    now,
                    None,
                )))
                .unwrap();
            order
                .apply(OrderEventAny::Accepted(OrderAccepted::new(
                    trader,
                    strategy,
                    instrument.id,
                    client,
                    venue,
                    account,
                    UUID4::new(),
                    now,
                    now,
                    false,
                    None,
                )))
                .unwrap();
            let trade = format!("trade-{venue}");

            let event = OrderFilled::new(
                trader,
                strategy,
                instrument.id,
                client,
                venue,
                account,
                TradeId::new(trade),
                OrderSide::Buy,
                order.order_type(),
                Quantity::from("0.25"),
                Price::from("0.60"),
                Currency::USD(),
                LiquiditySide::Maker,
                UUID4::new(),
                now,
                now,
                false,
                Some(position_id),
                Some(Money::from_decimal_exact(Decimal::ZERO, Currency::USD()).unwrap()),
                None,
                None,
            );

            order.apply(OrderEventAny::Filled(event.clone())).unwrap();
            let position = Position::new(&InstrumentAny::BinaryOption(instrument.clone()), event);
            fixture
                .cache
                .borrow_mut()
                .add_order(order.clone(), None, Some(*KALSHI_CLIENT_ID), false)
                .unwrap();
            fixture
                .cache
                .borrow_mut()
                .add_position_without_order(&position, OmsType::Netting)
                .unwrap();
            let mut state = fixture.private.state.lock().unwrap();
            state.restore(order);
            state
                .seed_positions([(instrument.id, position.signed_decimal_qty(), now)])
                .unwrap();
            let holds = pending_holds(&state, &empty_cross_snapshot()).unwrap();
            state
                .ledger
                .refresh(Decimal::new(100_001, 4), holds.into_iter().collect())
                .unwrap();
            let fixtures: Value =
                serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
            let mut row = fixtures["positions"]["market_positions"][0].clone();
            row["ticker"] = instrument.id.symbol.as_str().into();
            row["exchange_index"] = 3.into();
            row["subaccount_number"] = 0.into();
            row["position_fp"] = "0.25".into();
            fixture.replies.lock().unwrap().positions = Some(json!({
                "market_positions": [row], "event_positions": [], "cursor": "",
            }));
        }

        #[derive(Clone, Copy)]
        enum ReceiverShutdown {
            Graceful,
            Forced,
            ClosedAdmission,
        }

        async fn queued_fill(matching: bool, shutdown: ReceiverShutdown) {
            let independent = VenueOrderId::from("accounted-independent");
            let mut fixture = Box::pin(CrossFixture::with_subaccount(
                1,
                0,
                (!matching).then_some(independent),
            ))
            .await;

            let venue = if matching {
                fixture.venue()
            } else {
                independent
            };

            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            let group = TaskGroup::new();
            let token = group.cancellation_token();
            let (requests, pending) = tokio::sync::mpsc::unbounded_channel();
            let (startup, started) = tokio::sync::oneshot::channel();
            activate(&fixture.private, &token);
            let mut retiring = Box::pin(fixture.stream_clone().run(
                receiver,
                pending,
                token.clone(),
                startup,
            ));

            let read = if matches!(shutdown, ReceiverShutdown::ClosedAdmission) {
                None
            } else {
                let (entered, release) = fixture.gate("/historical/cutoff");
                release.add_permits(1);
                tokio::select! {
                    biased;
                    result = &mut retiring => panic!("private stream stopped before bootstrap: {result:?}"),
                    () = entered.notified() => (),
                }
                tokio::select! {
                    biased;
                    result = &mut retiring => panic!("private stream stopped before readiness: {result:?}"),
                    result = started => result.unwrap().unwrap(),
                }
                fixture.drain(0, 1);
                assert!(fixture.private.ready.load(Ordering::Acquire));
                requests.send(PrivateStreamCommand::Refresh).unwrap();
                tokio::select! {
                    biased;
                    result = &mut retiring => panic!("private stream ended before the gated read: {result:?}"),
                    () = entered.notified() => (),
                }
                Some(release)
            };

            let session = fixture.private.state.lock().unwrap().session.clone();
            let queued = fixture.decoded_fill(venue).await;
            sender.send(queued).unwrap();
            assert_eq!(fixture.private.state.lock().unwrap().session, session);

            match shutdown {
                ReceiverShutdown::Graceful => {
                    group.begin_shutdown();
                    retiring.await;
                }
                ReceiverShutdown::Forced => {
                    let (owned, inner_owned) = tokio::sync::oneshot::channel();
                    let (_hold, held) = tokio::sync::oneshot::channel::<()>();

                    group
                        .spawn(async move {
                            owned.send(()).unwrap();
                            let _ = held.await;
                            drop(retiring);
                        })
                        .unwrap();

                    inner_owned.await.unwrap();
                    group.begin_shutdown();
                    group
                        .finish_shutdown(Duration::from_millis(100), Duration::from_secs(1))
                        .await
                        .unwrap();
                }
                ReceiverShutdown::ClosedAdmission => {
                    group.begin_shutdown();
                    assert!(group.spawn(retiring).is_err());
                }
            }

            assert!(token.is_cancelled());
            fixture
                .private
                .state
                .lock()
                .unwrap()
                .retire_recovery(Some(&token), &fixture.private.ready);

            if let Some(release) = read {
                fixture.replies.lock().unwrap().gate = None;
                release.add_permits(1);
            }

            fixture.held(&[true]);
            let cached = fixture.cache.borrow().order_owned(&fixture.id()).unwrap();
            fixture.private.state.lock().unwrap().restore(cached);
            fixture.reconnect_transport().await;
            let (_sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            let mut active = fixture.private.own_receiver(receiver).unwrap();
            active.drain(&fixture.private, 1).await;
            fixture.notice();
            let result = recover_fixture(&fixture.private, active.receivers.back_mut().unwrap())
                .await
                .unwrap();
            fixture.drain(usize::from(!matching), usize::from(!matching));
            assert_eq!(
                (
                    matches!(result, RecoveryOutcome::Complete),
                    fixture
                        .private
                        .state
                        .lock()
                        .unwrap()
                        .ledger
                        .client_reservation(fixture.id())
                ),
                (!matching, matching.then_some(Decimal::new(75, 2))),
                "receiver retirement must preserve only linked contrary evidence"
            );
            fixture.held(&[matching]);
            assert_eq!(fixture.private.ready.load(Ordering::Acquire), !matching);

            if !matching {
                let assert_preserved = |fixture: &CrossFixture| {
                    let cache = fixture.cache.borrow();
                    let id = ClientOrderId::from("independent-order");
                    let order = cache.order(&id).unwrap();
                    let trade = TradeId::new(fixture.fill(venue)["fill_id"].as_str().unwrap());
                    assert_eq!(order.status(), OrderStatus::Filled);
                    assert_eq!(order.venue_order_id(), Some(venue));
                    assert_eq!(cache.client_order_id(&venue), Some(&id));
                    assert_eq!(order.trade_ids(), [&trade]);
                    let positions =
                        cache.positions_open(None, Some(&order.instrument_id()), None, None, None);
                    assert_eq!(positions.len(), 1);
                    assert_eq!(positions[0].signed_decimal_qty(), Decimal::new(25, 2));
                    assert_eq!(positions[0].trade_ids(), &[trade]);
                };

                assert_preserved(&fixture);
                let replay = fixture.decoded_fill(venue).await;
                let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
                sender.send(replay).unwrap();
                fixture.notice();
                assert!(matches!(
                    recover_fixture(&fixture.private, &mut receiver)
                        .await
                        .unwrap(),
                    RecoveryOutcome::Complete
                ));
                assert_eq!(fixture.drain(0, 1), 1);
                assert_preserved(&fixture);
                drop(active);
                fixture.reconnect_transport().await;
                let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
                let mut replacement = fixture.private.own_receiver(receiver).unwrap();
                replacement.drain(&fixture.private, 1).await;
                sender.send(fixture.decoded_fill(venue).await).unwrap();
                assert!(matches!(
                    recover_fixture(&fixture.private, replacement.receivers.back_mut().unwrap())
                        .await
                        .unwrap(),
                    RecoveryOutcome::Complete
                ));
                assert_eq!(fixture.drain(0, 1), 1);
                fixture.held(&[false]);
                assert!(fixture.private.ready.load(Ordering::Acquire));
                assert_preserved(&fixture);
            }
        }
    }

    #[tokio::test]
    async fn refresh_requests_coalesce_only_the_queued_burst() {
        let (sender, mut requests) = tokio::sync::mpsc::unbounded_channel();
        for _ in 0..8 {
            sender.send(PrivateStreamCommand::Refresh).unwrap();
        }

        assert!(matches!(
            PrivateStreamCommand::next_refresh(&mut requests).await,
            Some(PrivateStreamCommand::Refresh)
        ));
        assert!(requests.is_empty());

        sender.send(PrivateStreamCommand::Refresh).unwrap();
        drop(sender);
        assert!(matches!(
            PrivateStreamCommand::next_refresh(&mut requests).await,
            Some(PrivateStreamCommand::Refresh)
        ));
        assert!(
            PrivateStreamCommand::next_refresh(&mut requests)
                .await
                .is_none()
        );
    }

    #[rstest]
    #[case(Some(serde_json::json!(7)), false, true)]
    #[case(Some(serde_json::json!(0)), true, false)]
    #[case(Some(serde_json::json!(-1)), false, false)]
    #[case(Some(serde_json::Value::Null), false, false)]
    #[case(Some(serde_json::json!("7")), false, false)]
    #[case(None, true, false)]
    fn account_notices_require_matching_identity(
        #[case] identity: Option<serde_json::Value>,
        #[case] expected_primary: bool,
        #[case] expected_numbered: bool,
        #[values(0, 7)] subaccount: u32,
    ) {
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/websocket_messages.json")).unwrap();

        for key in ["fill", "position_notice", "order_native"] {
            for field in ["subaccount", "subaccount_number"] {
                let mut raw = fixtures[key].clone();
                let payload = raw["msg"].as_object_mut().unwrap();
                payload.remove("subaccount");
                payload.remove("subaccount_number");
                payload.insert("exchange_index".into(), 3.into());
                if let Some(value) = &identity {
                    payload.insert(field.into(), value.clone());
                }

                let message: KalshiWsMessage = serde_json::from_value(raw).unwrap();
                assert_eq!(
                    relevant(
                        &message,
                        &AccountQuery {
                            subaccount,
                            exchange_index: 3
                        }
                    ),
                    if subaccount == 0 {
                        expected_primary
                    } else {
                        expected_numbered
                    },
                    "{key} {field}"
                );
                assert!(!relevant(
                    &message,
                    &AccountQuery {
                        subaccount,
                        exchange_index: 1
                    }
                ));
            }
        }
    }

    #[rstest]
    #[case(KalshiWsEvent::Ready {generation: 2})]
    #[case(KalshiWsEvent::Error {generation: 2, message: "transport lost".into()})]
    fn preparation_epoch_change_invalidates_account_coverage(#[case] event: KalshiWsEvent) {
        let stream = stream(&KalshiDataClientConfig::default());
        let state = Arc::clone(&stream.state);
        let ready = Arc::clone(&stream.ready);
        state.lock().unwrap().epoch = Some((1, 2));
        let session = state.lock().unwrap().session.clone();

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        sender.send(event).unwrap();
        assert_eq!(
            stream
                .check_preparation(&mut receiver, &mut RecoveryNotices::default(), Ok(()))
                .unwrap_err()
                .to_string(),
            "private connection changed during preparation"
        );
        assert!(!ready.load(Ordering::Acquire));
        assert_ne!(state.lock().unwrap().session, session);
        assert_eq!(state.lock().unwrap().epoch, None);
        assert!(receiver.try_recv().is_err());
    }

    #[rstest]
    fn failed_preparation_drains_queued_order_notices() {
        let mut private = stream(&KalshiDataClientConfig::default());
        private.config.exchange_index = 3;
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let message = serde_json::from_value(serde_json::json!({
            "type": "user_order",
            "sid": 1,
            "msg": fixtures["order"]["order"],
        }))
        .unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let partial = serde_json::from_value(serde_json::json!({
            "type": "user_order",
            "sid": 1,
            "msg": {"order_id": "partial-order", "fill_count_fp": "0.00"},
        }))
        .unwrap();
        sender
            .send(KalshiWsEvent::Message {
                generation: 0,
                message: partial,
            })
            .unwrap();

        sender
            .send(KalshiWsEvent::Message {
                generation: 0,
                message,
            })
            .unwrap();

        let snapshot = KalshiExecutionSnapshot {
            orders: Vec::new(),
            fills: Vec::new(),
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: UnixNanos::from(543),
        };

        let mut notices = RecoveryNotices::default();

        private.confirm_orders_after_failed_preparation(
            &snapshot,
            (0, 0),
            &mut receiver,
            &mut notices,
        );

        assert!(receiver.is_empty());
        assert!(!private.ready.load(Ordering::Acquire));
        assert_eq!(
            private
                .state
                .lock()
                .unwrap()
                .check_notices(&snapshot, &[], &notices, u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            "REST recovery lacks a notified order",
        );
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    fn activate(private: &PrivateStream, token: &CancellationToken) {
        private
            .state
            .lock()
            .unwrap()
            .activate_recovery(token.clone(), None)
            .unwrap();
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    async fn recover_fixture(
        private: &PrivateStream,
        receiver: &mut PrivateReceiver,
    ) -> anyhow::Result<RecoveryOutcome> {
        let token = private
            .state
            .lock()
            .unwrap()
            .recovery_registration
            .as_ref()
            .map(|registration| registration.token.clone());

        let token = match token {
            Some(token) => token,
            None => {
                let token = CancellationToken::new();
                activate(private, &token);
                token
            }
        };

        private.recover(receiver, &token, &mut None).await
    }

    fn stream(transport: &KalshiDataClientConfig) -> PrivateStream {
        let (ws_client, _) = KalshiWebSocketClient::new(transport.clone()).unwrap();
        let clock = get_atomic_clock_realtime();

        let emitter = ExecutionEventEmitter::new(
            clock,
            "TRADER-001".into(),
            "KALSHI-001".into(),
            AccountType::Cash,
            Some(Currency::USD()),
        );

        let state = Arc::new(Mutex::new(PrivateState::new()));
        let ready = Arc::new(AtomicBool::new(true));

        PrivateStream {
            config: KalshiExecutionClientConfig::default(),
            http: KalshiHttpClient::new(transport).unwrap(),
            emitter,
            data_sender: None,
            state: Arc::clone(&state),
            definitions: Arc::new(InstrumentDefinitions::default()),
            instruments: HashSet::new(),
            ready: Arc::clone(&ready),
            ws_client,
        }
    }

    #[rstest]
    #[case::collected(false)]
    #[case::delayed(true)]
    #[tokio::test]
    async fn external_recovery_requires_complete_fills(#[case] delayed: bool) {
        use crate::http::{
            models::{BookSide, Event, Fill, FixedPoint, Market, Order as VenueOrder, OutcomeSide},
            parse::parse_instrument,
        };

        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let definitions: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let market: Market =
            serde_json::from_value(definitions["definitions"]["live"]["market"].clone()).unwrap();
        let event: Event =
            serde_json::from_value(definitions["definitions"]["live"]["event"].clone()).unwrap();
        let instrument = parse_instrument(&market, &event, UnixNanos::from(1)).unwrap();
        let mut orders = Vec::new();
        let mut fills = Vec::new();

        for (index, side, outcome) in [
            (0, BookSide::Bid, OutcomeSide::Yes),
            (1, BookSide::Ask, OutcomeSide::No),
        ] {
            let mut order: VenueOrder =
                serde_json::from_value(fixtures["order"]["order"].clone()).unwrap();
            order.order_id = format!("external-{index}");
            order.client_order_id.clear();
            order.ticker = instrument.id.symbol.to_string();
            order.book_side = side;
            order.outcome_side = outcome;
            order.status = VenueStatus::Executed;
            order.fill_count_fp = FixedPoint(Decimal::ONE);
            order.remaining_count_fp = FixedPoint(Decimal::ZERO);
            let mut fill: Fill =
                serde_json::from_value(fixtures["fills"]["fills"][0].clone()).unwrap();
            fill.fill_id = format!("external-fill-{index}");
            fill.order_id = order.order_id.clone();
            fill.book_side = side;
            fill.outcome_side = outcome;
            fill.ticker = order.ticker.clone();
            fill.market_ticker = order.ticker.clone();
            fill.count_fp = FixedPoint(Decimal::ONE);
            orders.push(order);
            fills.push(fill);
        }

        if delayed {
            fills.clear();
        }

        let mut private = stream(&KalshiDataClientConfig::default());
        private.instruments.insert(instrument.id);
        private
            .definitions
            .write()
            .unwrap()
            .insert(instrument.id, instrument);

        let snapshot = KalshiExecutionSnapshot {
            orders,
            fills,
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: UnixNanos::from(123),
        };

        let (sender, mut output) = tokio::sync::mpsc::unbounded_channel();
        private.emitter.set_sender(sender);
        let result = private.prepare_orders(&snapshot, snapshot.ts_init);

        if delayed {
            assert_eq!(
                result.err().unwrap().to_string(),
                "private order fill coverage is incomplete"
            );
        } else {
            let PreparedOrders { plans, holds, .. } = result.unwrap();
            assert_eq!(plans.len(), 2);
            assert!(holds.is_empty());
            assert!(
                plans
                    .iter()
                    .all(|plan| !plan.is_open() && plan.has_events())
            );
        }

        private.instruments.clear();
        assert_eq!(
            private
                .prepare_orders(&snapshot, snapshot.ts_init)
                .err()
                .unwrap()
                .to_string(),
            "external fill instrument must be loaded before execution connects"
        );
        assert!(output.try_recv().is_err());
        assert!(private.state.lock().unwrap().ledger.total_is_unknown());
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[tokio::test]
    async fn successive_stale_mapped_orders_reserve_preserved_plan_terms() {
        use nautilus_model::{
            enums::OrderType,
            events::{OrderAccepted, OrderEventAny, OrderSubmitted},
            orders::builder::OrderTestBuilder,
            types::{Price, Quantity},
        };

        use crate::http::{
            models::{BookSide, Event, Fill, FixedPoint, Market, Order as VenueOrder, OutcomeSide},
            parse::parse_instrument,
        };

        let definitions: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let market: Market =
            serde_json::from_value(definitions["definitions"]["live"]["market"].clone()).unwrap();
        let event: Event =
            serde_json::from_value(definitions["definitions"]["live"]["event"].clone()).unwrap();
        let instrument = parse_instrument(&market, &event, UnixNanos::from(1)).unwrap();
        let id = instrument.id;
        let mut private = stream(&KalshiDataClientConfig::default());
        private.definitions.write().unwrap().insert(id, instrument);
        let (sender, _output) = tokio::sync::mpsc::unbounded_channel();
        private.emitter.set_sender(sender);
        private
            .state
            .lock()
            .unwrap()
            .positions
            .insert(id, Decimal::ZERO);
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut source: VenueOrder =
            serde_json::from_value(fixtures["order"]["order"].clone()).unwrap();
        source.ticker = id.symbol.to_string();
        source.book_side = BookSide::Bid;
        source.outcome_side = OutcomeSide::Yes;
        source.fill_count_fp = FixedPoint(Decimal::new(75, 2));
        source.remaining_count_fp = FixedPoint(Decimal::new(25, 2));
        source.initial_count_fp = FixedPoint(Decimal::ONE);
        source.yes_price_dollars = FixedPoint(Decimal::new(6, 1));
        source.no_price_dollars = FixedPoint(Decimal::new(4, 1));
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(id)
            .client_order_id(source.client_order_id.as_str().into())
            .quantity(Quantity::from("2.00"))
            .price(Price::from("0.700000"))
            .build();
        let client_id = order.client_order_id();
        order
            .apply(OrderEventAny::Submitted(OrderSubmitted::new(
                order.trader_id(),
                order.strategy_id(),
                id,
                client_id,
                private.emitter.account_id(),
                UUID4::new(),
                UnixNanos::from(1),
                UnixNanos::from(1),
                None,
            )))
            .unwrap();
        order
            .apply(OrderEventAny::Accepted(OrderAccepted::new(
                order.trader_id(),
                order.strategy_id(),
                id,
                client_id,
                source.order_id.as_str().into(),
                private.emitter.account_id(),
                UUID4::new(),
                UnixNanos::from(timestamp(&source.last_update_time).unwrap().as_u64() + 1),
                UnixNanos::from(2),
                false,
                None,
            )))
            .unwrap();
        private.state.lock().unwrap().restore(order);
        let mut fill: Fill = serde_json::from_value(fixtures["fills"]["fills"][0].clone()).unwrap();
        fill.ticker = source.ticker.clone();
        fill.market_ticker = source.ticker.clone();
        fill.book_side = source.book_side;
        fill.outcome_side = source.outcome_side;
        fill.count_fp = source.fill_count_fp;
        fill.yes_price_dollars = source.yes_price_dollars;
        fill.no_price_dollars = source.no_price_dollars;

        let mut snapshot = KalshiExecutionSnapshot {
            orders: vec![source],
            fills: vec![fill],
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: UnixNanos::from(3),
        };

        let PreparedOrders { plans, holds, .. } =
            private.prepare_orders(&snapshot, snapshot.ts_init).unwrap();

        assert_eq!(plans.len(), 1);
        assert!(plans[0].mapped);
        assert_eq!(
            plans[0].hold_terms(),
            (Decimal::new(125, 2), Decimal::new(7, 1))
        );
        assert_eq!(
            holds,
            HashMap::from([(ReservationId::Client(client_id), Decimal::new(875, 3))])
        );
        assert!(private.state.lock().unwrap().mutations.is_empty());
        private
            .state
            .lock()
            .unwrap()
            .apply_plans(plans, &private.emitter)
            .unwrap();

        snapshot.orders[0].fill_count_fp = FixedPoint(Decimal::new(80, 2));
        snapshot.orders[0].remaining_count_fp = FixedPoint(Decimal::new(20, 2));
        let mut next = snapshot.fills[0].clone();
        next.fill_id = "fill-b".into();
        next.trade_id = "trade-b".into();
        next.count_fp = FixedPoint(Decimal::new(5, 2));
        next.created_time = Field::Value("2026-10-16T02:02:02.200000002Z".parse().unwrap());
        snapshot.fills.push(next);

        let PreparedOrders { plans, holds, .. } =
            private.prepare_orders(&snapshot, snapshot.ts_init).unwrap();

        assert_eq!(plans.len(), 1);
        assert!(plans[0].mapped);
        assert_eq!(
            plans[0].hold_terms(),
            (Decimal::new(120, 2), Decimal::new(7, 1))
        );
        assert_eq!(
            holds,
            HashMap::from([(ReservationId::Client(client_id), Decimal::new(84, 2))])
        );
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    #[case("determined", false)]
    #[case("finalized", true)]
    #[tokio::test]
    async fn settled_position_requires_final_market_evidence(
        #[case] status: &str,
        #[case] final_market: bool,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let definitions: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut market = definitions["definitions"]["settled"]["market"].clone();
        market["status"] = status.into();
        let ticker = market["ticker"].as_str().unwrap().to_string();
        let timestamp = market["settlement_ts"]
            .as_str()
            .unwrap()
            .parse::<jiff::Timestamp>()
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

        let transport = KalshiDataClientConfig {
            base_url_http: Some(format!("http://{}", listener.local_addr().unwrap()).into()),
            ..Default::default()
        };

        let body = serde_json::json!({"market": market}).to_string();

        let server = async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }

            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        };

        let server = tokio::spawn(server); // tokio-import-ok

        let mut stream = stream(&transport);
        stream.config.exchange_index = 2;
        let id = crate::common::parse::parse_instrument_id(&ticker).unwrap();
        stream
            .state
            .lock()
            .unwrap()
            .positions
            .insert(id, Decimal::ZERO);
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut position: crate::http::models::MarketPosition =
            serde_json::from_value(fixtures["positions"]["market_positions"][0].clone()).unwrap();
        position.ticker = ticker;
        position.exchange_index = 2;
        position.position_fp = crate::http::models::FixedPoint(Decimal::ZERO);
        position.last_updated_ts = timestamp;

        let snapshot = KalshiExecutionSnapshot {
            orders: Vec::new(),
            fills: Vec::new(),
            positions: Vec::new(),
            positions_settled: vec![position],
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: UnixNanos::from(u64::MAX - 1000),
        };

        let result = stream.prepare_settlements(&snapshot).await;
        server.await.unwrap();

        if final_market {
            let settlements = result.unwrap();
            assert_eq!(settlements.len(), 1);
            assert_eq!(settlements[0].instrument_id, id);
            assert_eq!(settlements[0].value, Decimal::ONE);
            assert_eq!(
                settlements[0].ts_event,
                nautilus_core::datetime::try_datetime_to_unix_nanos(timestamp).unwrap()
            );
            assert_eq!(settlements[0].net, None);
        } else {
            assert_eq!(
                result.err().unwrap().to_string(),
                "settlement market identity or shard mismatch"
            );
        }

        assert_eq!(stream.state.lock().unwrap().positions[&id], Decimal::ZERO);
        assert!(stream.state.lock().unwrap().ledger.total_is_unknown());
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    #[case::counted(2, 0, None, false, "")]
    #[case::foreign_shard(3, 0, None, false, "settlement lacks unique contract-count authority")]
    #[case::later_settlement(2, 1, None, false, "settlement counts or timestamp disagree")]
    #[case::repeat_in_page(2, 0, Some("3.25"), false, "")]
    #[case::repeat_across_pages(2, 0, Some("3.25"), true, "")]
    #[case::equal_at_another_scale(2, 0, Some("3.250"), false, "")]
    #[case::conflict_in_page(2, 0, Some("4.00"), false, "conflicting settlement record")]
    #[case::conflict_across_pages(2, 0, Some("4.00"), true, "conflicting settlement record")]
    #[tokio::test]
    async fn unknown_settled_position_takes_exposure_from_settlement_counts(
        #[case] shard: i32,
        #[case] delay_secs: i64,
        #[case] repeat_yes_count: Option<&str>,
        #[case] paged: bool,
        #[case] error: &str,
    ) {
        let definitions: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let market = definitions["definitions"]["settled"]["market"].clone();
        let ticker = market["ticker"].as_str().unwrap().to_string();
        let settled: jiff::Timestamp = market["settlement_ts"].as_str().unwrap().parse().unwrap();
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut position: crate::http::models::MarketPosition =
            serde_json::from_value(fixtures["positions"]["market_positions"][0].clone()).unwrap();
        position.ticker = ticker.clone();
        position.last_updated_ts = settled;
        let mut fill: crate::http::models::Fill =
            serde_json::from_value(fixtures["fills"]["fills"][0].clone()).unwrap();
        fill.ticker = ticker.clone();

        let snapshot = KalshiExecutionSnapshot {
            orders: Vec::new(),
            fills: vec![fill],
            positions: Vec::new(),
            positions_settled: vec![position],
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: UnixNanos::from(1),
        };

        let mut settlement = fixtures["settlements"]["settlements"][0].clone();
        settlement["ticker"] = ticker.clone().into();
        settlement["exchange_index"] = shard.into();
        settlement["settled_time"] = settled
            .checked_add(jiff::SignedDuration::from_secs(delay_secs))
            .unwrap()
            .to_string()
            .into();

        let repeat = repeat_yes_count.map(|count| {
            let mut repeat = settlement.clone();
            repeat["yes_count_fp"] = count.into();
            repeat
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

        let transport = KalshiDataClientConfig {
            base_url_http: Some(format!("http://{}", listener.local_addr().unwrap()).into()),
            api_key_id: Some("settled-net-test".into()),
            private_key: Some(keys::rsa_pkcs8().into()),
            ..Default::default()
        };

        let server = serve_recovery(listener, Arc::default(), move |target| {
            let body = match target.split('?').next().unwrap() {
                "/account/limits" => fixtures["limits"].clone(),
                "/account/endpoint_costs" => fixtures["costs"].clone(),
                "/portfolio/settlements" => match &repeat {
                    Some(repeat) if target.contains("cursor=next") => {
                        serde_json::json!({"settlements": [repeat], "cursor": ""})
                    }
                    Some(_) if paged => {
                        serde_json::json!({"settlements": [settlement], "cursor": "next"})
                    }
                    Some(repeat) => {
                        serde_json::json!({"settlements": [settlement, repeat], "cursor": ""})
                    }
                    None => serde_json::json!({"settlements": [settlement], "cursor": ""}),
                },
                path if path.starts_with("/markets/") => serde_json::json!({"market": market}),
                _ => panic!("unexpected target {target}"),
            };

            (200, body)
        });

        let server = tokio::spawn(server); // tokio-import-ok
        let mut stream = stream(&transport);
        stream.http = KalshiHttpClient::new_authenticated(&transport).unwrap();
        stream.config.exchange_index = 2;

        let result = stream.prepare_settlements(&snapshot).await;
        server.abort();

        if error.is_empty() {
            let settlements = result.unwrap();
            assert_eq!(settlements.len(), 1);
            assert_eq!(settlements[0].net, Some(Decimal::new(-125, 2)));
        } else {
            let actual = result.err().unwrap().to_string();
            assert!(actual.ends_with(error), "{actual}");
        }
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    #[case::found("order_id", "old-external".into(), "")]
    #[case::foreign_shard("exchange_index", 4.into(), "order shard mismatch")]
    #[case::foreign_order("order_id", "other-order".into(), "order lookup identity mismatch")]
    #[tokio::test]
    async fn order_absent_from_the_snapshot_is_looked_up(
        #[case] field: &str,
        #[case] value: serde_json::Value,
        #[case] error: &str,
        #[values(false, true)] owned: bool,
    ) {
        use nautilus_model::{
            enums::{OrderType, TimeInForce},
            events::{OrderAccepted, OrderEventAny},
            orders::builder::OrderTestBuilder,
            types::Price,
        };

        use crate::execution::submit::tests::pending_with_id;

        let (pending, _pending_output, _) = pending_with_id("looked-up-client");

        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let id = VenueOrderId::from("old-external");
        let mut order = fixtures["order"]["order"].clone();
        order["order_id"] = id.as_str().into();
        order["status"] = "canceled".into();
        order["fill_count_fp"] = "0.00".into();
        order["remaining_count_fp"] = "0.00".into();
        order["client_order_id"] = pending.order.client_order_id().as_str().into();
        order[field] = value;
        let expected: crate::http::models::Order = serde_json::from_value(order.clone()).unwrap();

        let mut notice: serde_json::Value = serde_json::from_str::<serde_json::Value>(
            include_str!("../../test_data/websocket_messages.json"),
        )
        .unwrap()["order_created_payload"]
            .clone();
        notice["order_id"] = id.as_str().into();

        let notice = KalshiWsMessage::UserOrder(crate::websocket::messages::KalshiDataMessage {
            id: None,
            sid: 1,
            seq: None,
            sending_ts_ms: None,
            msg: notice,
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

        let transport = KalshiDataClientConfig {
            base_url_http: Some(format!("http://{}", listener.local_addr().unwrap()).into()),
            api_key_id: Some("external-lookup-test".into()),
            private_key: Some(keys::rsa_pkcs8().into()),
            ..Default::default()
        };

        let peer = RecoveryResponses {
            fill: fixtures["fills"]["fills"][0].clone(),
            position: fixtures["positions"]["market_positions"][0].clone(),
            fixtures,
            order,
            archived: false,
            filled_at: 0,
        };

        let server = serve_recovery(listener, Arc::default(), move |target| {
            if target.starts_with("/portfolio/balance") {
                let mut balance = peer.fixtures["balance"].clone();
                balance["balance_dollars"] = "1.0000".into();
                (200, balance)
            } else {
                peer.response(target)
            }
        });

        let server = tokio::spawn(server); // tokio-import-ok
        let mut private = stream(&transport);
        private.http = KalshiHttpClient::new_authenticated(&transport).unwrap();

        {
            let mut state = private.state.lock().unwrap();
            state
                .ledger
                .refresh(
                    Decimal::ONE,
                    HashMap::from([(ReservationId::Venue(id), Decimal::new(1, 1))]),
                )
                .unwrap();

            if owned {
                let (accepted, _accepted_output, _) = pending_with_id("accepted-client");
                let mut order = accepted.order.clone();
                order
                    .apply(OrderEventAny::Accepted(OrderAccepted::new(
                        order.trader_id(),
                        order.strategy_id(),
                        order.instrument_id(),
                        order.client_order_id(),
                        id,
                        "KALSHI-007".into(),
                        UUID4::new(),
                        UnixNanos::from(1),
                        UnixNanos::from(1),
                        false,
                        None,
                    )))
                    .unwrap();
                state.restore(order);
            } else {
                state.notice(&notice, false, None).unwrap();
            }

            let single = OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(pending.order.instrument_id())
                .client_order_id(pending.order.client_order_id())
                .quantity(pending.order.quantity())
                .price(Price::from("0.600000"))
                .time_in_force(TimeInForce::Gtc)
                .post_only(true)
                .build();
            state.restore(single.clone());
            state.record_single_create(&single, &pending.request);
            assert!(state.has_single_creates());
            state.start = UnixNanos::from(20_000_000_000);
        }

        let (_sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();

        let query = AccountQuery {
            subaccount: 0,
            exchange_index: 3,
        };

        let result = private
            .collect(&mut receiver, &query, &mut RecoveryNotices::default())
            .await;
        server.abort();

        if error.is_empty() {
            assert_eq!(result.unwrap().snapshot.orders, vec![expected]);
        } else {
            let actual = result.err().unwrap().to_string();
            assert!(actual.contains(error), "{actual}");
        }

        assert_eq!(
            private.state.lock().unwrap().has_single_creates(),
            !error.is_empty()
        );
    }

    #[allow(
        dead_code,
        clippy::duplicate_mod,
        reason = "reuse the authentication fixtures in the library tests"
    )]
    mod keys {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/integration/keys.rs"
        ));
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    #[case(false, "2026-10-15T00:00:00Z", None, false)]
    #[case(true, "2026-10-15T00:00:00Z", None, false)]
    #[case::filled_after_adoption(
        false,
        "2026-10-24T00:00:00Z",
        Some("2026-10-15T00:00:00Z"),
        false
    )]
    #[case::covered_by_account(false, "2026-10-15T00:00:00Z", Some("2026-10-24T00:00:00Z"), false)]
    #[case::adopted_before_cutoff(
        false,
        "2026-10-16T02:00:00Z",
        Some("2026-10-16T02:00:00Z"),
        false
    )]
    #[case::filled_before_adoption(
        false,
        "2026-10-24T00:00:00Z",
        Some("2026-10-24T00:00:00Z"),
        false
    )]
    #[case::earlier_account_lookback(
        false,
        "2026-10-16T02:00:00Z",
        Some("2026-10-24T00:00:00Z"),
        false
    )]
    #[case(false, "2026-10-24T00:00:00Z", Some("2026-10-24T00:00:00Z"), true)]
    #[tokio::test]
    async fn bounded_recovery_resolves_old_orders_and_scopes_settlement_history(
        #[case] archived: bool,
        #[case] lookback: &str,
        #[case] adoption: Option<&str>,
        #[case] canceled_empty: bool,
    ) {
        use nautilus_model::{
            enums::OrderType,
            events::{OrderAccepted, OrderEventAny},
            orders::builder::OrderTestBuilder,
            types::{Price, Quantity},
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            let fixtures: serde_json::Value =
                serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
            let time = |value: &str| timestamp(&Field::Value(value.parse().unwrap())).unwrap();
            let start = time(lookback);
            let adopted = adoption.map(time);
            let mut source = fixtures["order"]["order"].clone();
            let mut fill = fixtures["fills"]["fills"][0].clone();
            let ticker = source["ticker"].as_str().unwrap().to_owned();
            fill["ticker"] = ticker.clone().into();
            fill["market_ticker"] = ticker.clone().into();
            fill["order_id"] = source["order_id"].clone();
            fill["count_fp"] = source["fill_count_fp"].clone();
            source["created_time"] = "2026-01-01T00:00:00Z".into();
            source["last_update_time"] = fill["created_time"].clone();
            source["status"] = if adopted.is_some() && !canceled_empty {
                "resting"
            } else {
                "canceled"
            }
            .into();

            if canceled_empty {
                source["fill_count_fp"] = "0.00".into();
                source["remaining_count_fp"] = "0.00".into();
            }

            let id = crate::common::parse::parse_instrument_id(&ticker).unwrap();
            let mut position = fixtures["positions"]["market_positions"][0].clone();
            position["ticker"] = ticker.clone().into();
            let mut owned = Vec::new();

            if let Some(adopted) = adopted {
                let mut order = OrderTestBuilder::new(OrderType::Limit)
                    .instrument_id(id)
                    .quantity(Quantity::from("5.75"))
                    .price(Price::from("0.600000"))
                    .ts_init(adopted)
                    .build();

                let accepted = OrderAccepted::new(
                    order.trader_id(),
                    order.strategy_id(),
                    id,
                    order.client_order_id(),
                    source["order_id"].as_str().unwrap().into(),
                    "KALSHI-001".into(),
                    UUID4::new(),
                    UnixNanos::from(2),
                    UnixNanos::from(3),
                    false,
                    None,
                );

                order.apply(OrderEventAny::Accepted(accepted)).unwrap();
                owned.push(order);
            }

            let expected_order: crate::http::models::Order =
                serde_json::from_value(source.clone()).unwrap();
            let expected_fill: crate::http::models::Fill =
                serde_json::from_value(fill.clone()).unwrap();
            let expected_position: crate::http::models::MarketPosition =
                serde_json::from_value(position.clone()).unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

            let transport = KalshiDataClientConfig {
                base_url_http: Some(format!("http://{}", listener.local_addr().unwrap()).into()),
                api_key_id: Some("bounded-test-key".into()),
                private_key: Some(keys::rsa_pkcs8().into()),
                ..Default::default()
            };

            let http = KalshiHttpClient::new_authenticated(&transport).unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let observed = Arc::clone(&requests);

            let filled_at = timestamp(&expected_fill.created_time).unwrap();

            let peer = RecoveryResponses {
                fixtures,
                order: source,
                fill,
                position,
                archived,
                filled_at: filled_at.as_seconds(),
            };

            let server = serve_recovery(listener, observed, move |target| peer.response(target));
            let server = tokio::spawn(server); // tokio-import-ok

            let tracked = if canceled_empty { Vec::new() } else { vec![id] };

            let snapshot = collect_recovery_snapshot(
                &http,
                &AccountQuery {
                    subaccount: 0,
                    exchange_index: 3,
                },
                start,
                &tracked,
                &owned,
                None,
                &Mutex::new(PrivateState::new()),
            )
            .await
            .unwrap();

            server.abort();
            assert_eq!(snapshot.orders, vec![expected_order]);
            assert_eq!(
                snapshot.fills,
                if canceled_empty {
                    Vec::new()
                } else {
                    vec![expected_fill]
                }
            );
            assert_eq!(snapshot.lookback_start, Some(start));

            if canceled_empty {
                assert_eq!(snapshot.positions, Vec::new());
                assert_eq!(snapshot.positions_settled, Vec::new());
            } else if adopted.is_some() {
                assert_eq!(snapshot.positions, vec![expected_position]);
                assert_eq!(snapshot.positions_settled, Vec::new());
            } else {
                assert_eq!(snapshot.positions, Vec::new());
                assert_eq!(snapshot.positions_settled, vec![expected_position]);
            }

            let requests = requests.lock().unwrap();

            if let Some(adopted) = adopted
                && !canceled_empty
            {
                let created = timestamp(&snapshot.orders[0].created_time).unwrap();

                let mut bounds = requests
                    .iter()
                    .filter(|target| {
                        target.starts_with("/historical/fills?") && target.contains("ticker=")
                    })
                    .map(|target| fill_query_bounds(target));

                let covered_from = start.min(adopted);
                assert_eq!(bounds.next().unwrap().0, adopted.as_seconds() - 1);
                assert_eq!(
                    bounds.next(),
                    (filled_at < covered_from)
                        .then_some((created.as_seconds() - 1, covered_from.as_seconds() + 1))
                );
                assert_eq!(bounds.next(), None);

                let cutoff = snapshot.cutoff.trades_created_ts.as_second() as u64;

                let live_backfill = requests
                    .iter()
                    .filter(|target| {
                        target.starts_with("/portfolio/fills?") && target.contains("order_id=")
                    })
                    .map(|target| fill_query_bounds(target))
                    .nth(1);

                assert_eq!(
                    live_backfill,
                    (filled_at < covered_from && adopted.as_seconds() >= cutoff)
                        .then_some((cutoff - 1, adopted.as_seconds() + 1))
                );
            }

            assert!(requests.iter().any(
                |target| target.starts_with("/portfolio/orders?") && target.contains("min_ts=")
            ));
            assert!(
                requests
                    .iter()
                    .any(|target| target.starts_with("/historical/orders?")
                        && target.contains("min_ts="))
            );
            assert_eq!(
                requests
                    .iter()
                    .filter(|target| target.starts_with("/portfolio/orders/"))
                    .count(),
                usize::from(adopted.is_none() || canceled_empty)
            );
        })
        .await
        .unwrap();
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    struct RecoveryResponses {
        fixtures: serde_json::Value,
        order: serde_json::Value,
        fill: serde_json::Value,
        position: serde_json::Value,
        archived: bool,
        filled_at: u64,
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    fn fill_query_bounds(target: &str) -> (u64, u64) {
        let (_, query) = target.split_once('?').unwrap();

        let value = |prefix| {
            query
                .split('&')
                .find_map(|field| field.strip_prefix(prefix))
                .unwrap()
                .parse()
                .unwrap()
        };

        (value("min_ts="), value("max_ts="))
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    impl RecoveryResponses {
        fn response(&self, target: &str) -> (u16, serde_json::Value) {
            let ticker = self.order["ticker"].as_str().unwrap();
            let resting = self.order["status"] == "resting";
            let no_fills = self.order["fill_count_fp"] == "0.00";
            let path = target.split('?').next().unwrap();

            let (status, body) = match path {
                "/account/limits" => (200, self.fixtures["limits"].clone()),
                "/account/endpoint_costs" => (200, self.fixtures["costs"].clone()),
                "/historical/cutoff" => (200, self.fixtures["cutoff"].clone()),
                "/portfolio/orders" if resting && target.contains("status=resting") => (
                    200,
                    serde_json::json!({"orders": [self.order], "cursor":""}),
                ),
                "/portfolio/orders" | "/historical/orders"
                    if target.contains("min_ts=") || target.contains("status=resting") =>
                {
                    (200, self.fixtures["empty_orders"].clone())
                }
                "/portfolio/orders" | "/historical/orders" => {
                    assert!(
                        target.contains(&format!("ticker={ticker}")),
                        "unbounded archive query {target}"
                    );

                    (
                        200,
                        serde_json::json!({"orders": [self.order], "cursor":""}),
                    )
                }
                "/historical/fills" if !no_fills => {
                    let (start, end) = fill_query_bounds(target);
                    if (start..=end).contains(&self.filled_at) {
                        let mut padding = self.fill.clone();
                        padding["fill_id"] = "past-window".into();
                        padding["created_time"] =
                            serde_json::json!(jiff::Timestamp::from_second(end as i64).unwrap());

                        (
                            200,
                            serde_json::json!({"fills": [self.fill, padding], "cursor":""}),
                        )
                    } else {
                        (200, self.fixtures["empty_fills"].clone())
                    }
                }
                "/portfolio/fills" | "/historical/fills" => {
                    let (start, end) = fill_query_bounds(target);
                    assert!(start <= end, "inverted fill query {target}");
                    (200, self.fixtures["empty_fills"].clone())
                }
                "/portfolio/positions" if !target.contains("settlement_status=settled") => {
                    let positions = if resting {
                        vec![self.position.clone()]
                    } else {
                        Vec::new()
                    };

                    (
                        200,
                        serde_json::json!({"market_positions":positions,"event_positions":[],"cursor":""}),
                    )
                }
                "/portfolio/positions" | "/historical/positions" => {
                    assert!(
                        target.contains(&format!("ticker={ticker}")),
                        "unbounded position history {target}"
                    );

                    (
                        200,
                        serde_json::json!({"market_positions":[self.position],"event_positions":[],"cursor":""}),
                    )
                }
                _ if path.starts_with("/portfolio/orders/") => {
                    if self.archived {
                        (404, serde_json::json!({}))
                    } else {
                        (200, serde_json::json!({"order":self.order}))
                    }
                }
                _ => panic!("unexpected target {target}"),
            };

            (status, body)
        }
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    async fn serve_recovery(
        listener: RecoveryListener,
        observed: Arc<Mutex<Vec<String>>>,
        reply: impl Fn(&str) -> (u16, serde_json::Value) + Send + 'static,
    ) {
        serve_recovery_responses(listener, move |target| {
            observed.lock().unwrap().push(target.clone());
            std::future::ready(reply(&target))
        })
        .await;
    }

    async fn serve_recovery_responses<F>(listener: RecoveryListener, reply: impl Fn(String) -> F)
    where
        F: Future<Output = (u16, serde_json::Value)>,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }

            let request = String::from_utf8(request).unwrap();
            let target = request
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .to_owned();

            if let Some(length) = request.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("Content-Length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            }) {
                socket.read_exact(&mut vec![0; length]).await.unwrap();
            }

            let (status, body) = reply(target).await;
            let body = body.to_string();
            let response = format!(
                "HTTP/1.1 {status} Response\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );

            if socket.write_all(response.as_bytes()).await.is_ok() {
                let _ = socket.flush().await;
            }
        }
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    thread_local! {
        static FILL_MISMATCH_LOGS: std::cell::RefCell<Vec<(log::Level, String)>> = const {
            std::cell::RefCell::new(Vec::new())
        };
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    fn capture_fill_mismatch_logs() -> bool {
        use std::process::Command;

        const CAPTURE_CHILD: &str = "NAUTILUS_KALSHI_TEST_FILL_MISMATCH_CAPTURE_CHILD";

        struct Capture;

        impl log::Log for Capture {
            fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
                metadata.target() == "nautilus_kalshi::execution::context"
            }

            fn log(&self, record: &log::Record<'_>) {
                if self.enabled(record.metadata()) {
                    FILL_MISMATCH_LOGS.with_borrow_mut(|logs| {
                        logs.push((record.level(), record.args().to_string()));
                    });
                }
            }

            fn flush(&self) {}
        }

        // The library suite also tests initialization of the process-global Nautilus logger.
        let thread = std::thread::current();
        let test_name = thread.name().expect("libtest must name the test thread");
        if std::env::var(CAPTURE_CHILD).as_deref() != Ok(test_name) {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test_name, "--test-threads=1", "--nocapture"])
                .env(CAPTURE_CHILD, test_name)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success()
                    && stdout.lines().any(|line| {
                        line.starts_with("test result: ok. 1 passed; 0 failed; 0 ignored;")
                    }),
                "Fill mismatch test failed in its capture process\n{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return false;
        }

        log::set_logger(&Capture).unwrap();
        log::set_max_level(log::LevelFilter::Trace);
        true
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    fn fill_mismatch_logs(trade_id: &str) -> Vec<(log::Level, String)> {
        let id = format!("trade_id={}", trade_id.escape_debug());
        FILL_MISMATCH_LOGS.with_borrow(|logs| {
            logs.iter()
                .filter(|(_, message)| {
                    message.starts_with("Kalshi repeated execution mismatch")
                        && message.split_whitespace().any(|field| field == id)
                })
                .cloned()
                .collect()
        })
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    fn assert_fill_mismatch_errors(trade_id: &str, count: usize) -> Vec<(log::Level, String)> {
        let logs = fill_mismatch_logs(trade_id);
        assert_eq!(logs.len(), count, "{trade_id}: {logs:?}");
        assert!(logs.iter().all(|(level, _)| *level == log::Level::Error));
        logs
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    fn repeated_fill_rows(
        fixtures: &serde_json::Value,
        instrument_id: InstrumentId,
        trade_id: &str,
    ) -> (serde_json::Value, serde_json::Value) {
        use serde_json::json;

        let ticker = instrument_id.symbol.as_str();
        let now = jiff::Timestamp::now().as_second();
        let accepted = jiff::Timestamp::from_second(now - 10).unwrap();
        let filled = accepted
            .checked_add(jiff::SignedDuration::from_secs(2))
            .unwrap();
        let updated = accepted
            .checked_add(jiff::SignedDuration::from_secs(5))
            .unwrap();
        let mut order = fixtures["order"]["order"].clone();
        order["ticker"] = ticker.into();
        order["client_order_id"] = "repeat-client".into();
        order["order_id"] = "repeat-order".into();
        order["book_side"] = "bid".into();
        order["initial_count_fp"] = "2.00".into();
        order["fill_count_fp"] = "0.75".into();
        order["remaining_count_fp"] = "1.25".into();
        order["yes_price_dollars"] = "0.600000".into();
        order["no_price_dollars"] = "0.400000".into();
        order["created_time"] = json!(accepted);
        order["last_update_time"] = json!(updated);
        let mut fill = fixtures["fills"]["fills"][0].clone();
        fill["ticker"] = ticker.into();
        fill["market_ticker"] = ticker.into();
        fill["order_id"] = order["order_id"].clone();
        fill["fill_id"] = trade_id.into();
        fill["trade_id"] = "wire-trade-id".into();
        fill["outcome_side"] = "yes".into();
        fill["count_fp"] = "0.75".into();
        fill["yes_price_dollars"] = "0.600000".into();
        fill["no_price_dollars"] = "0.400000".into();
        fill["fee_cost"] = "0.000001".into();
        fill["is_taker"] = false.into();
        fill["created_time"] = json!(filled);
        (order, fill)
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    fn repeated_fill_instrument() -> BinaryOption {
        let definitions: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut market = definitions["definitions"]["live"]["market"].clone();
        let mut event = definitions["definitions"]["live"]["event"].clone();
        market["exchange_index"] = 3.into();
        event["exchange_index"] = 3.into();
        crate::http::parse::parse_instrument(
            &serde_json::from_value(market).unwrap(),
            &serde_json::from_value(event).unwrap(),
            UnixNanos::from(1),
        )
        .unwrap()
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    fn repeated_fill_order(
        private: &mut PrivateStream,
        instrument: BinaryOption,
        source: &crate::http::models::Order,
    ) -> OrderAny {
        use nautilus_model::{
            enums::{OrderSide, OrderType},
            events::{OrderEventAny, OrderSubmitted},
            orders::builder::OrderTestBuilder,
            types::{Price, Quantity},
        };

        let id = instrument.id;
        private.definitions.write().unwrap().insert(id, instrument);
        private.instruments.insert(id);
        private.config.exchange_index = 3;
        let accepted = timestamp(&source.created_time).unwrap();
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(private.emitter.trader_id())
            .instrument_id(id)
            .client_order_id(source.client_order_id.as_str().into())
            .side(OrderSide::Buy)
            .quantity(Quantity::from_decimal_dp(source.initial_count_fp.0, 2).unwrap())
            .price(Price::from("0.700000"))
            .ts_init(accepted)
            .build();
        order
            .apply(OrderEventAny::Submitted(OrderSubmitted::new(
                order.trader_id(),
                order.strategy_id(),
                id,
                order.client_order_id(),
                private.emitter.account_id(),
                UUID4::new(),
                accepted,
                accepted,
                None,
            )))
            .unwrap();
        let mut state = private.state.lock().unwrap();
        state.restore(order.clone());
        state.seed_positions([]).unwrap();
        order
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    fn apply_repeated_fill_snapshot(private: &PrivateStream, snapshot: &KalshiExecutionSnapshot) {
        let prepared = private.prepare_orders(snapshot, snapshot.ts_init).unwrap();
        assert!(!prepared.incomplete_fills);
        private
            .state
            .lock()
            .unwrap()
            .apply_plans(prepared.plans, &private.emitter)
            .unwrap();
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    fn cache_repeated_fill(
        instrument: &BinaryOption,
        submitted: OrderAny,
        snapshot: &KalshiExecutionSnapshot,
    ) -> (Cache, PositionId) {
        use nautilus_common::messages::ExecutionEvent;
        use nautilus_model::{enums::OmsType, events::OrderEventAny, position::Position};

        let mut setup = stream(&KalshiDataClientConfig::default());
        setup
            .definitions
            .write()
            .unwrap()
            .insert(instrument.id, instrument.clone());
        setup.instruments.insert(instrument.id);
        let (sender, mut output) = tokio::sync::mpsc::unbounded_channel();
        setup.emitter.set_sender(sender);
        let position_id = PositionId::new(format!("{}-{}", instrument.id, submitted.strategy_id()));
        let mut cache = Cache::default();
        cache.add_instrument(instrument.clone().into()).unwrap();
        {
            let mut state = setup.state.lock().unwrap();
            state.restore(submitted.clone());
            state.seed_positions([]).unwrap();
        }
        cache.add_order(submitted, None, None, false).unwrap();
        apply_repeated_fill_snapshot(&setup, snapshot);

        let ExecutionEvent::Order(event @ OrderEventAny::Accepted(_)) = output.try_recv().unwrap()
        else {
            panic!("expected acceptance before recording the fill");
        };
        cache.update_order(&event).unwrap();
        let ExecutionEvent::Order(event @ OrderEventAny::Updated(_)) = output.try_recv().unwrap()
        else {
            panic!("expected the matching limit update");
        };
        cache.update_order(&event).unwrap();
        let ExecutionEvent::Order(OrderEventAny::Filled(mut fill)) = output.try_recv().unwrap()
        else {
            panic!("expected the original fill");
        };
        fill.position_id = Some(position_id);
        cache
            .update_order(&OrderEventAny::Filled(fill.clone()))
            .unwrap();
        let position = Position::new(&instrument.clone().into(), fill);
        cache.add_position(&position, OmsType::Netting).unwrap();
        assert!(output.is_empty());
        (cache, position_id)
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    #[case::quantity("count_fp", "0.74".into())]
    #[case::price("yes_price_dollars", "0.590000".into())]
    #[case::fee("fee_cost", "0.000002".into())]
    #[case::rest_fee("rest_fee", "0.000002".into())]
    #[case::liquidity("is_taker", true.into())]
    #[case::time("created_time", serde_json::Value::Null)]
    #[case::stale_snapshot("stale", "0.000002".into())]
    #[case::multiline_id("multiline_id", "0.000002".into())]
    fn repeated_fill_terms_across_snapshots(#[case] field: &str, #[case] value: serde_json::Value) {
        use nautilus_common::{cache::Cache, messages::ExecutionEvent};
        use nautilus_model::{
            enums::LiquiditySide,
            events::OrderEventAny,
            identifiers::TradeId,
            types::{Money, Price, Quantity},
        };
        use serde_json::{Value, json};

        if !capture_fill_mismatch_logs() {
            return;
        }

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let instrument = repeated_fill_instrument();
        let instrument_id = instrument.id;
        let trade_id = if field == "multiline_id" {
            "repeat\r\nmultiline".to_owned()
        } else {
            format!("repeat-{field}")
        };
        let trade_b = format!("{trade_id}-b");
        let (source, original) = repeated_fill_rows(&fixtures, instrument_id, &trade_id);
        let mut private = stream(&KalshiDataClientConfig::default());
        let (sender, mut output) = tokio::sync::mpsc::unbounded_channel();
        private.emitter.set_sender(sender);
        let mut snapshot = KalshiExecutionSnapshot {
            orders: vec![serde_json::from_value(source).unwrap()],
            fills: vec![serde_json::from_value(original.clone()).unwrap()],
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: get_atomic_clock_realtime().get_time_ns(),
        };
        let order = repeated_fill_order(&mut private, instrument.clone(), &snapshot.orders[0]);
        let client_id = order.client_order_id();
        let mut cache = Cache::default();
        cache.add_order(order, None, None, false).unwrap();
        let venue_id = VenueOrderId::from("repeat-order");
        let ts_event = timestamp(&snapshot.fills[0].created_time).unwrap();
        let commission = Money::from_decimal_exact(Decimal::new(1, 6), Currency::USD()).unwrap();
        let make_report = |snapshot: &KalshiExecutionSnapshot| {
            reports::fill(
                &snapshot.fills[0],
                &instrument,
                private.emitter.account_id(),
                &snapshot.orders[0],
                snapshot.ts_init,
            )
            .unwrap()
        };
        let original_report = make_report(&snapshot);

        apply_repeated_fill_snapshot(&private, &snapshot);
        let ExecutionEvent::Order(event @ OrderEventAny::Accepted(_)) = output.try_recv().unwrap()
        else {
            panic!("expected acceptance before the original fill");
        };
        cache.update_order(&event).unwrap();
        let ExecutionEvent::Order(event @ OrderEventAny::Updated(_)) = output.try_recv().unwrap()
        else {
            panic!("expected updated terms before the original fill");
        };
        cache.update_order(&event).unwrap();
        let ExecutionEvent::Order(OrderEventAny::Filled(recorded)) = output.try_recv().unwrap()
        else {
            panic!("expected original fill");
        };
        cache
            .update_order(&OrderEventAny::Filled(recorded.clone()))
            .unwrap();
        assert_eq!(recorded.trade_id, TradeId::from(trade_id.as_str()));
        assert_eq!(recorded.last_qty, Quantity::from("0.75"));
        assert_eq!(recorded.last_px, Price::from("0.600000"));
        assert_eq!(recorded.commission, Some(commission));
        assert_eq!(recorded.liquidity_side, LiquiditySide::Maker);
        assert_eq!(recorded.ts_event, ts_event);

        snapshot.ts_init = UnixNanos::from(snapshot.ts_init.as_u64() + 1);
        let identical_report = make_report(&snapshot);
        assert_ne!(original_report.report_id, identical_report.report_id);
        assert_ne!(original_report.ts_init, identical_report.ts_init);
        apply_repeated_fill_snapshot(&private, &snapshot);
        assert!(output.is_empty());
        assert!(fill_mismatch_logs(&trade_id).is_empty());
        assert_eq!(
            private.state.lock().unwrap().positions[&instrument_id],
            Decimal::new(75, 2)
        );

        let mut changed = original.clone();
        let last_update_time = snapshot.orders[0].last_update_time.clone();

        match field {
            "yes_price_dollars" => {
                changed[field] = value;
                changed["no_price_dollars"] = "0.410000".into();
            }
            "created_time" => {
                let time = original["created_time"]
                    .as_str()
                    .unwrap()
                    .parse::<jiff::Timestamp>()
                    .unwrap();
                changed[field] = json!(
                    time.checked_add(jiff::SignedDuration::from_nanos(1))
                        .unwrap()
                );
            }
            "stale" => {
                changed["fee_cost"] = value;
                snapshot.orders[0].last_update_time = snapshot.fills[0].created_time.clone();
            }
            "rest_fee" | "multiline_id" => changed["fee_cost"] = value,
            _ => changed[field] = value,
        }

        snapshot.fills[0] = serde_json::from_value(changed).unwrap();
        let mut received = make_report(&snapshot);

        if field == "rest_fee" {
            received.client_order_id = None;
            assert_eq!(cache.client_order_id(&venue_id), Some(&client_id));
            let mut state = private.state.lock().unwrap();
            let start = state.start;
            let session = state.session.clone();
            let omitted = HashSet::from([venue_id]);
            state
                .admit_reports(
                    &cache,
                    &[],
                    std::slice::from_ref(&received),
                    Some((&omitted, UnixNanos::default())),
                )
                .unwrap();
            assert!(fill_mismatch_logs(&trade_id).is_empty());
            state
                .admit_reports(&cache, &[], std::slice::from_ref(&received), None)
                .unwrap();
            assert_eq!(state.start, start);
            assert_eq!(state.session, session);
            assert!(!state.reports_admitted);
            assert_eq!(received.commission.as_decimal(), Decimal::new(2, 6));
            assert_fill_mismatch_errors(&trade_id, 1);
            state.invalidate_coverage();
        }

        if field == "stale" {
            assert!(
                private
                    .prepare_orders(&snapshot, snapshot.ts_init)
                    .unwrap()
                    .plans
                    .is_empty()
            );
        } else {
            apply_repeated_fill_snapshot(&private, &snapshot);
        }

        let logs = assert_fill_mismatch_errors(&trade_id, 1);
        assert_eq!(
            logs[0].1,
            format!(
                "Kalshi repeated execution mismatch account_id={} instrument_id={instrument_id} \
                 client_order_id={client_id} venue_order_id={venue_id} trade_id={} order_side=BUY \
                 recorded[last_qty={} last_px={} commission={:?} liquidity_side={} ts_event_ns={}] \
                 received[last_qty={} last_px={} commission={} liquidity_side={} ts_event_ns={}]",
                recorded.account_id,
                trade_id.escape_debug(),
                recorded.last_qty,
                recorded.last_px,
                recorded.commission,
                recorded.liquidity_side,
                recorded.ts_event.as_u64(),
                received.last_qty,
                received.last_px,
                received.commission,
                received.liquidity_side,
                received.ts_event.as_u64(),
            )
        );

        if field == "multiline_id" {
            assert!(logs[0].1.contains(r"trade_id=repeat\r\nmultiline "));
            assert!(!logs[0].1.contains(['\r', '\n']));
            assert!(logs[0].1.ends_with(']'));
        }

        apply_repeated_fill_snapshot(&private, &snapshot);
        if field == "is_taker" {
            snapshot.fills[0].fee_cost.0 += Decimal::new(3, 6);
        } else {
            snapshot.fills[0].is_taker = true;
        }

        apply_repeated_fill_snapshot(&private, &snapshot);
        snapshot.orders[0].last_update_time = last_update_time;
        snapshot.fills[0] = serde_json::from_value(original).unwrap();
        apply_repeated_fill_snapshot(&private, &snapshot);
        assert!(output.is_empty());
        assert_eq!(fill_mismatch_logs(&trade_id), logs);

        snapshot.orders[0].fill_count_fp.0 = Decimal::new(80, 2);
        snapshot.orders[0].remaining_count_fp.0 = Decimal::new(120, 2);
        let mut b = snapshot.fills[0].clone();
        b.fill_id.clone_from(&trade_b);
        b.count_fp.0 = Decimal::new(5, 2);
        snapshot.fills.push(b);
        apply_repeated_fill_snapshot(&private, &snapshot);
        let ExecutionEvent::Order(OrderEventAny::Filled(fill)) = output.try_recv().unwrap() else {
            panic!("expected the second trade on the same order");
        };
        assert_eq!(fill.trade_id, TradeId::from(trade_b.as_str()));
        assert!(fill_mismatch_logs(&trade_b).is_empty());
        snapshot.fills[1].fee_cost.0 += Decimal::new(1, 6);
        apply_repeated_fill_snapshot(&private, &snapshot);
        assert!(output.is_empty());
        let b_logs = assert_fill_mismatch_errors(&trade_b, 1);
        assert!(b_logs[0].1.contains(
            "recorded[last_qty=0.05 last_px=0.600000 commission=Some(Money(0.000001, USD)) "
        ));
        assert!(
            b_logs[0]
                .1
                .contains("received[last_qty=0.05 last_px=0.600000 commission=0.000002 USD ")
        );
        assert_eq!(fill_mismatch_logs(&trade_id), logs);

        let state = private.state.lock().unwrap();
        assert_eq!(state.positions[&instrument_id], Decimal::new(80, 2));
        let order = &state.orders[&client_id].order;
        let fills: Vec<_> = order
            .events_ref()
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill),
                _ => None,
            })
            .collect();
        assert_eq!(fills, [&recorded, &fill]);

        if field == "rest_fee" {
            let mut fresh = PrivateState::new();
            fresh
                .admit_reports(&cache, &[], std::slice::from_ref(&received), None)
                .unwrap();
            let fresh_logs = assert_fill_mismatch_errors(&trade_id, 2);
            fresh
                .admit_reports(&cache, &[], std::slice::from_ref(&received), None)
                .unwrap();
            assert_eq!(fill_mismatch_logs(&trade_id), fresh_logs);

            fresh.restore(cache.order_owned(&client_id).unwrap());
            fresh
                .seed_positions([(instrument_id, recorded.last_qty.as_decimal(), ts_event)])
                .unwrap();

            assert!(!fresh.reports_admitted);
            assert_eq!(fresh.positions[&instrument_id], Decimal::new(75, 2));
        }
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    fn repeated_fill_external_order_publishes_only_new_trades() {
        use nautilus_common::messages::{ExecutionEvent, ExecutionReport};
        use nautilus_model::identifiers::TradeId;
        use serde_json::Value;

        if !capture_fill_mismatch_logs() {
            return;
        }

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let instrument = repeated_fill_instrument();
        let id = instrument.id;
        let trade_a = "repeat-external-a";
        let trade_b = "repeat-external-b";
        let (source, fill) = repeated_fill_rows(&fixtures, id, trade_a);
        let mut snapshot = KalshiExecutionSnapshot {
            orders: vec![serde_json::from_value(source).unwrap()],
            fills: vec![serde_json::from_value(fill).unwrap()],
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: get_atomic_clock_realtime().get_time_ns(),
        };
        let mut private = stream(&KalshiDataClientConfig::default());
        private.config.exchange_index = 3;
        private.definitions.write().unwrap().insert(id, instrument);
        private.instruments.insert(id);
        private
            .state
            .lock()
            .unwrap()
            .seed_positions([(id, Decimal::ZERO, snapshot.ts_init)])
            .unwrap();
        let (sender, mut output) = tokio::sync::mpsc::unbounded_channel();
        private.emitter.set_sender(sender);

        let mut apply_and_read = |snapshot: &KalshiExecutionSnapshot, expected_snapshots| {
            apply_repeated_fill_snapshot(&private, snapshot);
            let mut fills = Vec::new();
            let mut snapshots = 0;

            while let Ok(event) = output.try_recv() {
                match event {
                    ExecutionEvent::Report(ExecutionReport::Fill(fill)) => {
                        fills.push(fill.trade_id);
                    }
                    ExecutionEvent::Report(ExecutionReport::OrderWithFills(_, fills)) => {
                        assert!(fills.is_empty());
                        snapshots += 1;
                    }
                    other => panic!("unexpected execution event {other:?}"),
                }
            }

            assert_eq!(snapshots, expected_snapshots);
            fills
        };
        assert_eq!(apply_and_read(&snapshot, 2), [TradeId::from(trade_a)]);
        assert!(fill_mismatch_logs(trade_a).is_empty());

        snapshot.orders[0].fill_count_fp.0 = Decimal::new(80, 2);
        snapshot.orders[0].remaining_count_fp.0 = Decimal::new(120, 2);
        let mut b = snapshot.fills[0].clone();
        b.fill_id = trade_b.to_owned();
        b.count_fp.0 = Decimal::new(5, 2);
        snapshot.fills[0].fee_cost.0 += Decimal::new(1, 6);
        snapshot.fills.push(b);

        assert_eq!(apply_and_read(&snapshot, 1), [TradeId::from(trade_b)]);
        let logs = assert_fill_mismatch_errors(trade_a, 1);
        assert!(apply_and_read(&snapshot, 1).is_empty());
        assert_eq!(fill_mismatch_logs(trade_a), logs);
        assert!(fill_mismatch_logs(trade_b).is_empty());
        assert_eq!(
            private.state.lock().unwrap().positions[&id],
            Decimal::new(80, 2)
        );
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    fn repeated_fill_compares_the_latest_event_for_the_trade() {
        use nautilus_common::messages::ExecutionEvent;
        use nautilus_model::{
            events::{OrderEventAny, OrderFilled},
            identifiers::TradeId,
            types::{Price, Quantity},
        };
        use serde_json::Value;

        if !capture_fill_mismatch_logs() {
            return;
        }

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let instrument = repeated_fill_instrument();
        let id = instrument.id;
        let trade_a = "repeat-restated-a";
        let (source, fill) = repeated_fill_rows(&fixtures, id, trade_a);
        let mut snapshot = KalshiExecutionSnapshot {
            orders: vec![serde_json::from_value(source).unwrap()],
            fills: vec![serde_json::from_value(fill).unwrap()],
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: get_atomic_clock_realtime().get_time_ns(),
        };
        let mut private = stream(&KalshiDataClientConfig::default());
        let (sender, mut output) = tokio::sync::mpsc::unbounded_channel();
        private.emitter.set_sender(sender);
        let client_id =
            repeated_fill_order(&mut private, instrument, &snapshot.orders[0]).client_order_id();
        apply_repeated_fill_snapshot(&private, &snapshot);
        let original = std::iter::from_fn(|| output.try_recv().ok())
            .find_map(|event| match event {
                ExecutionEvent::Order(OrderEventAny::Filled(fill)) => Some(fill),
                _ => None,
            })
            .unwrap();
        let mut order = private.state.lock().unwrap().orders[&client_id]
            .order
            .clone();
        let original_price = original.last_px;
        let restated = OrderFilled {
            event_id: UUID4::new(),
            last_px: Price::from("0.590000"),
            ..original
        };
        order
            .apply(OrderEventAny::Filled(restated.clone()))
            .unwrap();
        let b = OrderFilled {
            event_id: UUID4::new(),
            trade_id: TradeId::from("repeat-restated-b"),
            last_qty: Quantity::from("0.05"),
            ts_event: UnixNanos::from(restated.ts_event.as_u64() + 1),
            ..restated.clone()
        };
        order.apply(OrderEventAny::Filled(b)).unwrap();
        assert_eq!(order.filled_qty(), Quantity::from("0.80"));
        {
            let mut state = private.state.lock().unwrap();
            *state = PrivateState::new();
            let ts_last = order.ts_last();
            state.restore(order);
            state
                .seed_positions([(id, Decimal::new(80, 2), ts_last)])
                .unwrap();
        }

        snapshot.orders[0].fill_count_fp.0 = Decimal::new(80, 2);
        snapshot.orders[0].remaining_count_fp.0 = Decimal::new(120, 2);
        snapshot.fills[0].yes_price_dollars.0 = restated.last_px.as_decimal();
        snapshot.fills[0].no_price_dollars.0 = Decimal::ONE - restated.last_px.as_decimal();
        apply_repeated_fill_snapshot(&private, &snapshot);
        assert!(fill_mismatch_logs(trade_a).is_empty());

        snapshot.fills[0].yes_price_dollars.0 = original_price.as_decimal();
        snapshot.fills[0].no_price_dollars.0 = Decimal::ONE - original_price.as_decimal();
        apply_repeated_fill_snapshot(&private, &snapshot);
        let logs = assert_fill_mismatch_errors(trade_a, 1);
        assert!(
            logs[0]
                .1
                .contains("recorded[last_qty=0.75 last_px=0.590000 ")
        );
        assert!(
            logs[0]
                .1
                .contains("received[last_qty=0.75 last_px=0.600000 ")
        );
        assert!(output.is_empty());
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    fn repeated_fill_batch_visits_order_history_once() {
        use std::cell::Cell;

        use nautilus_model::{
            events::{OrderEventAny, OrderFilled},
            identifiers::TradeId,
            types::{Money, Price, Quantity},
        };
        use serde_json::Value;

        if !capture_fill_mismatch_logs() {
            return;
        }

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let instrument = repeated_fill_instrument();
        let (source, mut fill) = repeated_fill_rows(&fixtures, instrument.id, "repeat-batch-a");
        fill["trade_id"] = fill["fill_id"].clone();
        let snapshot = KalshiExecutionSnapshot {
            orders: vec![serde_json::from_value(source).unwrap()],
            fills: vec![serde_json::from_value(fill).unwrap()],
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: get_atomic_clock_realtime().get_time_ns(),
        };
        let mut private = stream(&KalshiDataClientConfig::default());
        let (sender, _output) = tokio::sync::mpsc::unbounded_channel();
        private.emitter.set_sender(sender);
        let client_id = repeated_fill_order(&mut private, instrument.clone(), &snapshot.orders[0])
            .client_order_id();
        apply_repeated_fill_snapshot(&private, &snapshot);
        let mut state = private.state.lock().unwrap();
        let mut order = state.orders[&client_id].order.clone();
        let OrderEventAny::Filled(original) = order.events_ref().last().unwrap() else {
            panic!("expected recorded A");
        };
        let restated = OrderFilled {
            event_id: UUID4::new(),
            last_px: Price::from("0.590000"),
            ..original.clone()
        };
        order
            .apply(OrderEventAny::Filled(restated.clone()))
            .unwrap();

        let mut a = reports::fill(
            &snapshot.fills[0],
            &instrument,
            private.emitter.account_id(),
            &snapshot.orders[0],
            snapshot.ts_init,
        )
        .unwrap();
        a.last_px = restated.last_px;
        let mut reports = vec![a];

        for (offset, trade_id) in [(1, "repeat-batch-b"), (2, "repeat-batch-c")] {
            let fill = OrderFilled {
                event_id: UUID4::new(),
                trade_id: TradeId::from(trade_id),
                last_qty: Quantity::from("0.05"),
                ts_event: UnixNanos::from(restated.ts_event.as_u64() + offset),
                ..restated.clone()
            };
            let mut report = reports[0].clone();
            report.report_id = UUID4::new();
            report.trade_id = fill.trade_id;
            report.last_qty = fill.last_qty;
            report.ts_event = fill.ts_event;
            order.apply(OrderEventAny::Filled(fill)).unwrap();
            reports.push(report);
        }
        assert_eq!(order.filled_qty(), Quantity::from("0.85"));

        let events = order.events_ref();
        assert!(
            events
                .iter()
                .any(|event| !matches!(event, OrderEventAny::Filled(_)))
        );
        let visits = Cell::new(0);
        let batch = state.compare_recovery_fills(
            client_id,
            events.iter().inspect(|_| visits.set(visits.get() + 1)),
            &reports,
        );
        assert_eq!(visits.get(), events.len());

        for report in &reports {
            let recorded = batch
                .matching(report)
                .expect("each requested trade must match");
            assert_eq!(recorded.trade_id, report.trade_id);
            assert_eq!(recorded.last_qty, report.last_qty);
            assert_eq!(recorded.last_px, report.last_px);
        }
        assert_eq!(
            batch.matching(&reports[0]).unwrap().last_px,
            Price::from("0.590000")
        );
        FILL_MISMATCH_LOGS.with_borrow(|logs| {
            assert!(
                !logs
                    .iter()
                    .any(|(_, message)| message.starts_with("Kalshi repeated execution mismatch"))
            );
        });

        // Make each trade mismatch in turn to verify equal reports used no FIFO slots.
        let changed_fee = Money::from_decimal_exact(Decimal::new(2, 6), Currency::USD()).unwrap();

        for index in 0..reports.len() {
            let mut changed = reports.clone();
            changed[index].commission = changed_fee;
            state.compare_recovery_fills(
                client_id,
                events.iter().inspect(|_| visits.set(visits.get() + 1)),
                &changed,
            );
            assert_eq!(visits.get(), (index + 2) * events.len());
            for (other, row) in reports.iter().enumerate() {
                assert_fill_mismatch_errors(row.trade_id.as_str(), usize::from(other <= index));
            }
        }
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    fn repeated_fill_fifo_eviction_only_restores_logging() {
        use nautilus_common::messages::ExecutionEvent;
        use nautilus_model::events::OrderEventAny;
        use serde_json::Value;

        if !capture_fill_mismatch_logs() {
            return;
        }

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let instrument = repeated_fill_instrument();
        let id = instrument.id;
        let trade_id = "repeat-fifo-first";
        let (mut source, fill) = repeated_fill_rows(&fixtures, id, trade_id);
        source["initial_count_fp"] = "20.00".into();
        source["fill_count_fp"] = "10.75".into();
        source["remaining_count_fp"] = "9.25".into();
        let mut snapshot = KalshiExecutionSnapshot {
            orders: vec![serde_json::from_value(source).unwrap()],
            fills: vec![serde_json::from_value(fill).unwrap()],
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: get_atomic_clock_realtime().get_time_ns(),
        };

        for index in 0..1_000 {
            let mut next = snapshot.fills[0].clone();
            next.fill_id = format!("repeat-fifo-{index}");
            next.count_fp.0 = Decimal::new(1, 2);
            snapshot.fills.push(next);
        }

        let mut private = stream(&KalshiDataClientConfig::default());
        let (sender, mut output) = tokio::sync::mpsc::unbounded_channel();
        private.emitter.set_sender(sender);
        let client_id =
            repeated_fill_order(&mut private, instrument, &snapshot.orders[0]).client_order_id();
        apply_repeated_fill_snapshot(&private, &snapshot);
        let delivered = std::iter::from_fn(|| output.try_recv().ok())
            .filter(|event| matches!(event, ExecutionEvent::Order(OrderEventAny::Filled(_))))
            .count();
        assert_eq!(delivered, 1_001);
        let recorded = private.state.lock().unwrap().orders[&client_id]
            .order
            .clone();

        apply_repeated_fill_snapshot(&private, &snapshot);
        FILL_MISMATCH_LOGS.with_borrow(|logs| {
            assert!(
                !logs
                    .iter()
                    .any(|(_, message)| message.starts_with("Kalshi repeated execution mismatch"))
            );
        });
        assert!(output.is_empty());
        {
            let state = private.state.lock().unwrap();
            assert_eq!(state.positions[&id], Decimal::new(1075, 2));
            assert_eq!(
                state.orders[&client_id].order.events_ref(),
                recorded.events_ref()
            );
        }

        let mut overflow = snapshot.fills.pop().unwrap();
        for fill in &mut snapshot.fills {
            fill.fee_cost.0 += Decimal::new(1, 6);
        }

        apply_repeated_fill_snapshot(&private, &snapshot);
        FILL_MISMATCH_LOGS.with_borrow(|logs| {
            let mismatches: Vec<_> = logs
                .iter()
                .filter(|(_, message)| message.starts_with("Kalshi repeated execution mismatch"))
                .collect();
            assert_eq!(mismatches.len(), 1_000);
            assert!(
                mismatches
                    .iter()
                    .all(|(level, _)| *level == log::Level::Error)
            );
        });
        assert_fill_mismatch_errors(trade_id, 1);

        snapshot.fills.truncate(1);
        apply_repeated_fill_snapshot(&private, &snapshot);
        assert_fill_mismatch_errors(trade_id, 1);

        overflow.fee_cost.0 += Decimal::new(1, 6);
        let first = std::mem::replace(&mut snapshot.fills[0], overflow);
        apply_repeated_fill_snapshot(&private, &snapshot);
        assert_fill_mismatch_errors(trade_id, 1);
        assert_fill_mismatch_errors("repeat-fifo-999", 1);

        snapshot.fills[0] = first;
        apply_repeated_fill_snapshot(&private, &snapshot);
        assert_fill_mismatch_errors(trade_id, 2);
        assert!(output.is_empty());
        let state = private.state.lock().unwrap();
        assert_eq!(state.positions[&id], Decimal::new(1075, 2));
        assert_eq!(
            state.orders[&client_id].order.events_ref(),
            recorded.events_ref()
        );
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[tokio::test]
    async fn repeated_fill_public_query_logs_before_incomplete_coverage_rejection() {
        use std::{cell::RefCell, rc::Rc};

        use nautilus_common::{clients::ExecutionClient, messages::execution::GenerateFillReports};
        use nautilus_live::ExecutionClientCore;
        use nautilus_model::{
            enums::OmsType,
            events::OrderEventAny,
            identifiers::TradeId,
            types::{Money, Quantity},
        };
        use serde_json::{Value, json};

        use crate::execution::KalshiExecutionClient;

        if !capture_fill_mismatch_logs() {
            return;
        }

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let instrument = repeated_fill_instrument();
        let id = instrument.id;
        let trade_a = TradeId::from("repeat-query-a");
        let trade_b = TradeId::from("repeat-query-b");
        let (mut source, mut a) = repeated_fill_rows(&fixtures, id, trade_a.as_str());
        a["trade_id"] = a["fill_id"].clone();
        let original = KalshiExecutionSnapshot {
            orders: vec![serde_json::from_value(source.clone()).unwrap()],
            fills: vec![serde_json::from_value(a.clone()).unwrap()],
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: get_atomic_clock_realtime().get_time_ns(),
        };
        let filled_at: jiff::Timestamp = a["created_time"].as_str().unwrap().parse().unwrap();
        let second_at = filled_at
            .checked_add(jiff::SignedDuration::from_secs(1))
            .unwrap();
        let mut b = a.clone();
        b["fill_id"] = trade_b.as_str().into();
        b["trade_id"] = b["fill_id"].clone();
        b["count_fp"] = "0.05".into();
        b["created_time"] = json!(second_at);
        source["fill_count_fp"] = "0.80".into();
        source["remaining_count_fp"] = "1.20".into();
        let fee = Money::from_decimal_exact(Decimal::new(1, 6), Currency::USD()).unwrap();
        let new_fee = Money::from_decimal_exact(Decimal::new(2, 6), Currency::USD()).unwrap();
        let venue_id = VenueOrderId::from("repeat-order");

        let mut setup = stream(&KalshiDataClientConfig::default());
        let submitted = repeated_fill_order(&mut setup, instrument.clone(), &original.orders[0]);
        let client_id = submitted.client_order_id();
        let account_id = setup.emitter.account_id();
        let (cache, position_id) = cache_repeated_fill(&instrument, submitted, &original);
        let history = cache.order_owned(&client_id).unwrap().events_ref().to_vec();
        let cache = Rc::new(RefCell::new(cache));

        let (listener, address) = bind_recovery_peer().await;
        let observed = Arc::new(Mutex::new(Vec::new()));
        let responses = Arc::new(Mutex::new(Vec::new()));
        let replies = Arc::clone(&responses);
        let server = serve_recovery(listener, Arc::clone(&observed), move |target| {
            let body = match target.split('?').next().unwrap() {
                "/account/limits" => fixtures["limits"].clone(),
                "/account/endpoint_costs" => fixtures["costs"].clone(),
                "/historical/cutoff" => fixtures["cutoff"].clone(),
                "/portfolio/orders" => json!({"orders": [source], "cursor": ""}),
                "/historical/orders" => fixtures["empty_orders"].clone(),
                "/portfolio/fills" => {
                    let mut replies = replies.lock().unwrap();
                    let mut a = a.clone();
                    if replies.len() < 2 {
                        a["count_fp"] = "0.74".into();
                    } else {
                        a["fee_cost"] = "0.000002".into();
                    }
                    let body = json!({"fills": [a, b], "cursor": ""});
                    replies.push((target.to_owned(), body.clone()));
                    body
                }
                "/historical/fills" => fixtures["empty_fills"].clone(),
                _ => panic!("unexpected request {target}"),
            };
            (200, body)
        });

        let http = tokio::spawn(server); // tokio-import-ok
        let config = KalshiExecutionClientConfig {
            api_key_id: Some("repeat-test".into()),
            private_key: Some(keys::ed25519_pkcs8().into()),
            base_url_http: Some(format!("http://{address}").into()),
            http_timeout_secs: 1,
            exchange_index: 3,
            account_id,
            ..Default::default()
        };
        let core = ExecutionClientCore::new(
            setup.emitter.trader_id(),
            "TEST".into(),
            instrument.id.venue,
            OmsType::Netting,
            config.account_id,
            AccountType::Cash,
            Some(Currency::USD()),
            Rc::clone(&cache),
        );
        let mut client = KalshiExecutionClient::new(core, config).unwrap();
        assert!(!client.is_connected());
        let (output, events) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(output);
        client.ready.store(true, Ordering::Release);
        let (session, start, epoch, reports_admitted) = {
            let mut state = client.private.lock().unwrap();
            state.epoch = Some((3, 5));
            (
                state.session.clone(),
                state.start,
                state.epoch,
                state.reports_admitted,
            )
        };
        let probe_start = UnixNanos::from(1);
        let check_cache = || {
            let cache = cache.borrow();
            let cached = cache.order_owned(&client_id).unwrap();
            assert_eq!(cached.events_ref(), history);
            assert_eq!(cached.filled_qty(), Quantity::from("0.75"));
            let OrderEventAny::Filled(recorded) = cached.events_ref().last().unwrap() else {
                panic!("expected A in the cached history");
            };
            assert_eq!(recorded.trade_id, trade_a);
            assert_eq!(recorded.commission, Some(fee));
            let position = cache.position_owned(&position_id).unwrap();
            assert_eq!(position.signed_decimal_qty(), Decimal::new(75, 2));
            assert_eq!(position.commissions(), [fee]);
        };
        let command = GenerateFillReports::new(
            UUID4::new(),
            UnixNanos::from(1),
            Some(id),
            Some(venue_id),
            None,
            None,
            None,
            None,
            None,
        );

        for attempt in 1..=2 {
            let error = client
                .generate_fill_reports(command.clone())
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "order fills are not yet completely visible"
            );
            let logs = assert_fill_mismatch_errors(trade_a.as_str(), 1);
            let message = &logs[0].1;
            assert!(message.contains("recorded[last_qty=0.75 "));
            assert!(message.contains("received[last_qty=0.74 "));
            assert!(message.ends_with(']'), "{message}");
            assert!(
                message
                    .split_whitespace()
                    .any(|field| field == format!("account_id={account_id}"))
            );
            assert!(
                message
                    .split_whitespace()
                    .any(|field| field == format!("instrument_id={id}"))
            );
            assert!(
                message
                    .split_whitespace()
                    .any(|field| field == format!("client_order_id={client_id}"))
            );
            assert!(
                message
                    .split_whitespace()
                    .any(|field| field == format!("venue_order_id={venue_id}"))
            );
            assert!(fill_mismatch_logs(trade_b.as_str()).is_empty());
            assert_eq!(responses.lock().unwrap().len(), attempt);
            let state = client.private.lock().unwrap();
            assert_eq!(state.session, session);
            assert_eq!(state.start, start);
            assert_eq!(state.epoch, epoch);
            assert_eq!(state.reports_admitted, reports_admitted);
            let barrier = state.barrier.lock().unwrap();
            assert_eq!(barrier.recovery_start(start, probe_start), start);
            assert!(!barrier.is_blocked());
            assert!(client.ready.load(Ordering::Acquire));
            check_cache();
            assert!(events.is_empty());
        }

        let returned = client.generate_fill_reports(command).await.unwrap();
        assert_eq!(returned.len(), 2);
        assert_eq!(returned[0].trade_id, trade_a);
        assert_eq!(returned[0].last_qty, Quantity::from("0.75"));
        assert_eq!(returned[0].commission, new_fee);
        assert_eq!(returned[1].trade_id, trade_b);
        assert_eq!(returned[1].last_qty, Quantity::from("0.05"));
        assert_eq!(returned[1].commission, fee);
        assert_fill_mismatch_errors(trade_a.as_str(), 1);
        assert!(fill_mismatch_logs(trade_b.as_str()).is_empty());
        check_cache();
        assert!(events.is_empty());
        {
            let state = client.private.lock().unwrap();
            assert_ne!(state.session, session);
            assert_eq!(state.start, returned[1].ts_event);
            assert_eq!(state.epoch, None);
            assert!(state.reports_admitted);
            assert_eq!(
                state
                    .barrier
                    .lock()
                    .unwrap()
                    .recovery_start(state.start, probe_start),
                probe_start
            );
        }

        let observed = observed.lock().unwrap();

        for (path, count) in [
            ("/account/limits", 1),
            ("/account/endpoint_costs", 1),
            ("/historical/cutoff", 3),
            ("/portfolio/orders", 3),
            ("/historical/orders", 3),
            ("/portfolio/fills", 3),
            ("/historical/fills", 3),
        ] {
            assert_eq!(
                observed
                    .iter()
                    .filter(|target| target.split('?').next() == Some(path))
                    .count(),
                count,
                "{path}: {observed:?}"
            );
        }
        let responses = responses.lock().unwrap();
        assert_eq!(responses.len(), 3);
        for (index, (target, body)) in responses.iter().enumerate() {
            assert!(target.contains("order_id=repeat-order"), "{target}");
            assert!(target.contains("exchange_index=3"), "{target}");
            assert!(
                target.contains(&format!("ticker={}", id.symbol)),
                "{target}"
            );
            assert_eq!(body["fills"][0]["fill_id"], trade_a.as_str());
            assert_eq!(
                body["fills"][0]["count_fp"],
                if index < 2 { "0.74" } else { "0.75" }
            );
            assert_eq!(
                body["fills"][0]["fee_cost"],
                if index < 2 { "0.000001" } else { "0.000002" }
            );
            assert_eq!(body["fills"][1]["fill_id"], trade_b.as_str());
            assert_eq!(body["fills"][1]["count_fp"], "0.05");
        }
        http.abort();
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    #[case::short(
        "0.74",
        true,
        false,
        false,
        Some("order fills are not yet completely visible"),
        2,
        1
    )]
    #[case::excess(
        "0.76",
        true,
        false,
        false,
        Some("collected fills exceed order filled count"),
        1,
        1
    )]
    #[case::missing(
        "0.75",
        false,
        false,
        false,
        Some("order fills are not yet completely visible"),
        1,
        0
    )]
    #[case::complete("0.75", true, false, false, None, 1, 1)]
    #[case::omitted_history(
        "0.75",
        true,
        true,
        false,
        Some("order fills are not yet completely visible"),
        1,
        1
    )]
    #[case::notice_conflict(
        "0.74",
        true,
        false,
        true,
        Some("order fills are not yet completely visible"),
        1,
        0
    )]
    #[tokio::test]
    async fn repeated_fill_mass_status_coverage(
        #[case] received_qty: &str,
        #[case] include_b: bool,
        #[case] omitted_history: bool,
        #[case] notice_conflict: bool,
        #[case] expected_error: Option<&str>,
        #[case] attempts: usize,
        #[case] mismatch_count: usize,
    ) {
        use std::{cell::RefCell, rc::Rc};

        use nautilus_common::clients::ExecutionClient;
        use nautilus_live::ExecutionClientCore;
        use nautilus_model::{enums::OmsType, types::Quantity};
        use serde_json::{Value, json};

        use crate::execution::KalshiExecutionClient;

        const TRADE_A: &str = "repeat-mass-a";
        const TRADE_B: &str = "repeat-mass-b";
        const OMITTED_TRADE: &str = "repeat-mass-prior";

        if !capture_fill_mismatch_logs() {
            return;
        }

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let instrument = repeated_fill_instrument();
        let id = instrument.id;
        let (mut order, mut a) = repeated_fill_rows(&fixtures, id, TRADE_A);
        a["trade_id"] = a["fill_id"].clone();
        let original = KalshiExecutionSnapshot {
            orders: vec![serde_json::from_value(order.clone()).unwrap()],
            fills: vec![serde_json::from_value(a.clone()).unwrap()],
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: get_atomic_clock_realtime().get_time_ns(),
        };
        let b_time = timestamp(&original.fills[0].created_time).unwrap();
        let mut b = a.clone();
        b["fill_id"] = TRADE_B.into();
        b["trade_id"] = TRADE_B.into();
        b["count_fp"] = "0.05".into();
        let filled_at: jiff::Timestamp = a["created_time"].as_str().unwrap().parse().unwrap();
        let second_at = filled_at
            .checked_add(jiff::SignedDuration::from_secs(1))
            .unwrap();
        b["created_time"] = json!(second_at);
        order["fill_count_fp"] = "0.80".into();
        order["remaining_count_fp"] = "1.20".into();
        a["count_fp"] = received_qty.into();
        if expected_error.is_none() || omitted_history {
            a["fee_cost"] = "0.000002".into();
        }

        let mut orders = vec![order.clone()];
        let mut fills = vec![a.clone()];
        if include_b {
            fills.push(b);
        }

        if omitted_history {
            let mut prior = order;
            prior["order_id"] = "prior-order".into();
            prior["client_order_id"] = "".into();
            prior["status"] = "canceled".into();
            prior["remaining_count_fp"] = "0.00".into();
            let mut fill = a;
            fill["order_id"] = prior["order_id"].clone();
            fill["fill_id"] = OMITTED_TRADE.into();
            fill["trade_id"] = OMITTED_TRADE.into();
            orders.push(prior);
            fills.push(fill);
        }

        let mut setup = stream(&KalshiDataClientConfig::default());
        let submitted = repeated_fill_order(&mut setup, instrument.clone(), &original.orders[0]);
        let client_id = submitted.client_order_id();
        let account_id = setup.emitter.account_id();
        let (cache, position_id) = cache_repeated_fill(&instrument, submitted, &original);
        let history = cache.order_owned(&client_id).unwrap().events_ref().to_vec();
        let commissions = cache.position_owned(&position_id).unwrap().commissions();
        let cache = Rc::new(RefCell::new(cache));

        let (listener, address) = bind_recovery_peer().await;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server = serve_recovery(listener, Arc::clone(&requests), move |target| {
            let body = match target.split('?').next().unwrap() {
                "/account/limits" => fixtures["limits"].clone(),
                "/account/endpoint_costs" => fixtures["costs"].clone(),
                "/historical/cutoff" => fixtures["cutoff"].clone(),
                "/portfolio/orders" => json!({"orders": orders, "cursor": ""}),
                "/historical/orders" => fixtures["empty_orders"].clone(),
                "/portfolio/fills" => json!({"fills": fills, "cursor": ""}),
                "/historical/fills" => fixtures["empty_fills"].clone(),
                "/portfolio/positions" | "/historical/positions" => {
                    fixtures["empty_positions"].clone()
                }
                _ => panic!("unexpected request {target}"),
            };
            (200, body)
        });

        let http = tokio::spawn(server); // tokio-import-ok
        let config = KalshiExecutionClientConfig {
            api_key_id: Some("repeat-test".into()),
            private_key: Some(keys::ed25519_pkcs8().into()),
            base_url_http: Some(format!("http://{address}").into()),
            http_timeout_secs: 1,
            exchange_index: 3,
            account_id,
            ..Default::default()
        };
        let core = ExecutionClientCore::new(
            setup.emitter.trader_id(),
            "TEST".into(),
            id.venue,
            OmsType::Netting,
            account_id,
            AccountType::Cash,
            Some(Currency::USD()),
            Rc::clone(&cache),
        );
        let mut client = KalshiExecutionClient::new(core, config).unwrap();
        let (output, events) = tokio::sync::mpsc::unbounded_channel();
        client.emitter.set_sender(output);
        client.ready.store(true, Ordering::Release);
        {
            let mut state = client.private.lock().unwrap();
            state.epoch = Some((3, 5));

            if notice_conflict {
                let mut notice = serde_json::from_str::<Value>(include_str!(
                    "../../test_data/websocket_messages.json"
                ))
                .unwrap()["fill_native"]
                    .clone();
                notice["msg"]["trade_id"] = TRADE_B.into();
                notice["msg"]["fill_id"] = TRADE_B.into();
                notice["msg"]["order_id"] = "different-order".into();
                notice["msg"]["market_ticker"] = id.symbol.as_str().into();
                notice["msg"]["ts_ms"] = json!(b_time.as_u64() / 1_000_000 + 1000);
                state
                    .notice(&serde_json::from_value(notice).unwrap(), false, None)
                    .unwrap();
            }
        }

        let probe_start = UnixNanos::from(1);
        let state_snapshot = || {
            let state = client.private.lock().unwrap();
            let barrier = state.barrier.lock().unwrap();
            (
                state.session.clone(),
                state.start,
                state.epoch,
                state.reports_admitted,
                barrier.recovery_start(state.start, probe_start),
                barrier.is_blocked(),
                state.has_fill_notice(id),
                client.ready.load(Ordering::Acquire),
            )
        };
        let before = state_snapshot();
        assert_eq!(before.6, notice_conflict);
        assert!(before.7);
        let venue_id = VenueOrderId::from("repeat-order");

        for attempt in 1..=attempts {
            let result = client.generate_mass_status(None).await;
            if let Some(expected) = expected_error {
                assert_eq!(result.unwrap_err().to_string(), expected);
                assert_eq!(
                    state_snapshot(),
                    before,
                    "coverage failure changed private state"
                );
            } else {
                let mass = result.unwrap().unwrap();
                assert!(mass.reports_complete());
                assert_eq!(
                    mass.order_reports()[&venue_id].filled_qty,
                    Quantity::from("0.80")
                );
                let reports = mass.fill_reports();
                let reports = &reports[&venue_id];
                assert_eq!(reports.len(), 2);
                let a = reports
                    .iter()
                    .find(|fill| fill.trade_id.as_str() == TRADE_A)
                    .unwrap();
                let b = reports
                    .iter()
                    .find(|fill| fill.trade_id.as_str() == TRADE_B)
                    .unwrap();
                assert_eq!(a.last_qty, Quantity::from("0.75"));
                assert_eq!(a.commission.as_decimal(), Decimal::new(2, 6));
                assert_eq!(b.last_qty, Quantity::from("0.05"));
                assert_eq!(b.commission.as_decimal(), Decimal::new(1, 6));
                let (session, start, epoch, admitted, recovery_start, ..) = state_snapshot();
                assert_ne!(session, before.0);
                assert!(start < before.1);
                assert_eq!(epoch, None);
                assert!(admitted);
                assert_eq!(recovery_start, probe_start);
            }

            assert!(events.is_empty());
            {
                let cache = cache.borrow();
                let order = cache.order_owned(&client_id).unwrap();
                assert_eq!(order.events_ref(), history);
                assert_eq!(order.filled_qty(), Quantity::from("0.75"));
                let position = cache.position_owned(&position_id).unwrap();
                assert_eq!(position.signed_decimal_qty(), Decimal::new(75, 2));
                assert_eq!(position.commissions(), commissions);
            }
            assert_eq!(requests.lock().unwrap().len(), 2 + 8 * attempt);
            let logs = assert_fill_mismatch_errors(TRADE_A, mismatch_count);
            for (_, message) in logs {
                assert!(message.contains("recorded[last_qty=0.75 "));
                assert!(message.contains(&format!("received[last_qty={received_qty} ")));
                assert!(message.ends_with(']'));
            }
            assert_fill_mismatch_errors(TRADE_B, 0);
            assert_fill_mismatch_errors(OMITTED_TRADE, 0);
        }
        http.abort();
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[tokio::test]
    async fn repeated_fill_recovery_uses_recorded_quantity_without_redelivery() {
        use futures_util::StreamExt;
        use nautilus_common::messages::{ExecutionEvent, ExecutionReport};
        use nautilus_model::{
            enums::LiquiditySide,
            events::OrderEventAny,
            identifiers::TradeId,
            types::{Money, Price, Quantity},
        };
        use serde_json::{Value, json};

        if !capture_fill_mismatch_logs() {
            return;
        }

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let instrument = repeated_fill_instrument();
        let id = instrument.id;
        let trade = TradeId::from("repeat-warm-a");
        let (source, mut fill) = repeated_fill_rows(&fixtures, id, trade.as_str());
        fill["trade_id"] = fill["fill_id"].clone();
        let original = KalshiExecutionSnapshot {
            orders: vec![serde_json::from_value(source.clone()).unwrap()],
            fills: vec![serde_json::from_value(fill.clone()).unwrap()],
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: get_atomic_clock_realtime().get_time_ns(),
        };
        let filled_at: jiff::Timestamp = fill["created_time"].as_str().unwrap().parse().unwrap();
        let ts_event = timestamp(&original.fills[0].created_time).unwrap();
        let cash = Decimal::new(9955, 2);
        let net = Decimal::new(75, 2);
        let commission = Money::from_decimal_exact(Decimal::new(1, 6), Currency::USD()).unwrap();

        let (listener, address) = bind_recovery_peer().await;
        let (websocket, ws_address) = bind_recovery_peer().await;
        let transport = KalshiDataClientConfig {
            api_key_id: Some("repeat-test".into()),
            private_key: Some(keys::rsa_pkcs8().into()),
            base_url_http: Some(format!("http://{address}").into()),
            base_url_ws: Some(format!("ws://{ws_address}/ws").into()),
            ws_timeout_secs: 5,
            ..Default::default()
        };
        fill["count_fp"] = "0.74".into();
        let reads = Arc::new(Mutex::new(Vec::new()));
        let fill_replies = Arc::clone(&reads);
        let server = serve_recovery(listener, Arc::default(), move |target| {
            let body = match target.split('?').next().unwrap() {
                "/account/limits" => fixtures["limits"].clone(),
                "/account/endpoint_costs" => fixtures["costs"].clone(),
                "/portfolio/balance" => {
                    let mut balance = fixtures["balance"].clone();
                    balance["balance_dollars"] = "99.5500".into();
                    balance["updated_ts"] = filled_at.as_second().into();
                    balance
                }
                "/historical/cutoff" => fixtures["cutoff"].clone(),
                "/portfolio/orders" => json!({"orders": [source], "cursor": ""}),
                "/historical/orders" => fixtures["empty_orders"].clone(),
                "/portfolio/fills" => {
                    fill_replies
                        .lock()
                        .unwrap()
                        .push((target.to_owned(), fill.clone()));
                    json!({"fills": [fill], "cursor": ""})
                }
                "/historical/fills" => fixtures["empty_fills"].clone(),
                "/portfolio/positions" if !target.contains("settlement_status=settled") => {
                    let mut position = fixtures["positions"]["market_positions"][0].clone();
                    position["ticker"] = id.symbol.as_str().into();
                    position["position_fp"] = "0.75".into();
                    position["market_exposure_dollars"] = "0.450000".into();
                    position["realized_pnl_dollars"] = "0.000000".into();
                    position["fees_paid_dollars"] = "0.000001".into();
                    position["last_updated_ts"] = source["last_update_time"].clone();
                    json!({"market_positions": [position], "event_positions": [], "cursor": ""})
                }
                "/portfolio/positions" | "/historical/positions" => {
                    fixtures["empty_positions"].clone()
                }
                _ => panic!("unexpected request {target}"),
            };
            (200, body)
        });

        let http = tokio::spawn(server); // tokio-import-ok

        let socket = tokio::spawn(async move {
            // tokio-import-ok
            let (socket, _) = websocket.accept().await.unwrap();
            let mut ws_client = tokio_tungstenite::accept_async(socket).await.unwrap();
            while ws_client.next().await.is_some() {}
        });

        let mut private = stream(&transport);
        private.http = KalshiHttpClient::new_authenticated(&transport).unwrap();
        let (ws_client, _wire_events) = KalshiWebSocketClient::new(transport).unwrap();
        ws_client.connect().await.unwrap();
        private.ws_client = ws_client;
        private.ready.store(false, Ordering::Release);
        let submitted = repeated_fill_order(&mut private, instrument.clone(), &original.orders[0]);
        let client_id = submitted.client_order_id();
        private
            .state
            .lock()
            .unwrap()
            .ledger
            .refresh(cash, HashMap::new())
            .unwrap();
        let (cache, position_id) = cache_repeated_fill(&instrument, submitted, &original);
        let cached = cache.order_owned(&client_id).unwrap();
        let history = cached.events_ref().to_vec();
        let OrderEventAny::Filled(recorded) = history.last().unwrap() else {
            panic!("expected A in the original history");
        };
        assert_eq!(recorded.trade_id, trade);
        assert_eq!(recorded.last_qty, Quantity::from("0.75"));
        assert_eq!(recorded.last_px, Price::from("0.600000"));
        assert_eq!(recorded.commission, Some(commission));
        assert_eq!(recorded.liquidity_side, LiquiditySide::Maker);
        assert_eq!(recorded.ts_event, ts_event);
        {
            let mut state = private.state.lock().unwrap();
            state.restore(cached);
            let retained = &state.orders[&client_id].order;
            assert!(retained.trade_ids().contains(&&trade));
            assert_eq!(retained.filled_qty(), Quantity::from("0.75"));
            assert_eq!(retained.price(), Some(Price::from("0.600000")));
            assert_eq!(state.positions[&id], Decimal::ZERO);
            assert!(!state.report_covered(client_id, Some(trade), net));
        }
        assert!(fill_mismatch_logs(trade.as_str()).is_empty());

        let (output, mut events) = tokio::sync::mpsc::unbounded_channel();
        private.emitter.set_sender(output);
        let (pending, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut check_publications = || {
            let mut accounts = 0;
            let mut positions = 0;

            while let Ok(event) = events.try_recv() {
                match event {
                    ExecutionEvent::Account(account) => {
                        assert_eq!(account.account_id, private.emitter.account_id());
                        assert!(account.is_reported);
                        assert!(account.info.is_some());
                        assert_eq!(account.balances[0].total.as_decimal(), cash);
                        assert_eq!(account.balances[0].locked.as_decimal(), net);
                        accounts += 1;
                    }
                    ExecutionEvent::Report(ExecutionReport::Position(position)) => {
                        assert_eq!(position.instrument_id, id);
                        assert_eq!(position.signed_decimal_qty, net);
                        positions += 1;
                    }
                    ExecutionEvent::Report(ExecutionReport::OrderWithFills(_, fills)) => {
                        assert!(fills.is_empty(), "{fills:?}");
                    }
                    other => panic!("unexpected execution event {other:?}"),
                }
            }
            assert_eq!(accounts, 1);
            assert_eq!(positions, 1);

            let position = cache.position_owned(&position_id).unwrap();
            assert_eq!(position.signed_decimal_qty(), net);
            assert_eq!(position.commissions(), [commission]);
            let cached = cache.order_owned(&client_id).unwrap();
            assert_eq!(cached.events_ref(), history);
            assert_eq!(cached.filled_qty(), Quantity::from("0.75"));
            let state = private.state.lock().unwrap();
            let retained = &state.orders[&client_id].order;
            assert_eq!(retained.events_ref(), history);
            assert_eq!(retained.filled_qty(), Quantity::from("0.75"));
            assert_eq!(state.positions[&id], net);
            assert!(state.report_covered(client_id, Some(trade), net));
        };
        let check_read = |minimum| {
            let reads = reads.lock().unwrap();
            let (target, fill) = reads.last().unwrap();
            assert_eq!(reads.len(), minimum);
            assert!(!target.contains("order_id="), "{target}");
            let bound = |name| {
                target
                    .split_once('?')
                    .unwrap()
                    .1
                    .split('&')
                    .find_map(|field| {
                        let (key, value) = field.split_once('=').unwrap();
                        (key == name).then(|| value.parse::<i64>().unwrap())
                    })
            };
            assert!(
                bound("min_ts").unwrap() <= filled_at.as_second(),
                "{target}"
            );
            assert!(
                bound("max_ts").unwrap() >= filled_at.as_second(),
                "{target}"
            );
            assert_eq!(fill["fill_id"], trade.as_str());
            assert_eq!(fill["count_fp"], "0.74");
        };

        let outcome = recover_fixture(&private, &mut receiver).await;
        check_read(1);
        assert!(
            matches!(outcome, Ok(RecoveryOutcome::Complete)),
            "{outcome:?}"
        );
        assert!(private.ready.load(Ordering::Acquire));
        check_publications();
        let logs = assert_fill_mismatch_errors(trade.as_str(), 1);
        assert!(logs[0].1.contains("recorded[last_qty=0.75 "));
        assert!(logs[0].1.contains("received[last_qty=0.74 "));

        let reopen = get_atomic_clock_realtime().get_time_ns();
        {
            let mut state = private.state.lock().unwrap();
            state
                .barrier
                .lock()
                .unwrap()
                .observe(&cache, private.emitter.account_id());
            state.advance_recovery(reopen);
            assert_eq!(state.start, reopen);
        }
        pending
            .send(KalshiWsEvent::Message {
                generation: 0,
                message: serde_json::from_value(json!({
                    "type": "fill", "sid": 0,
                    "msg": {"trade_id": trade.as_str(), "fill_id": trade.as_str(),
                        "order_id": "repeat-order", "market_ticker": id.symbol.as_str(),
                        "exchange_index": 3, "subaccount": 0, "ts_ms": filled_at.as_millisecond()},
                }))
                .unwrap(),
            })
            .unwrap();

        let outcome = recover_fixture(&private, &mut receiver).await;
        check_read(2);
        assert!(
            matches!(outcome, Ok(RecoveryOutcome::Complete)),
            "{outcome:?}"
        );
        assert!(private.ready.load(Ordering::Acquire));
        check_publications();
        assert_eq!(fill_mismatch_logs(trade.as_str()), logs);

        private.ws_client.stop().await.unwrap();
        http.abort();
        socket.abort();
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    #[case::unchanged_position("0.75")]
    #[case::lower_position("0.74")]
    #[tokio::test]
    async fn repeated_fill_recovery_rejects_lower_cumulative_quantity(#[case] venue_net: &str) {
        use std::sync::atomic::AtomicUsize;

        use futures_util::StreamExt;
        use nautilus_common::messages::{ExecutionEvent, ExecutionReport};
        use nautilus_model::{events::OrderEventAny, types::Quantity};
        use serde_json::{Value, json};
        use tokio::sync::{Notify, mpsc, oneshot}; // tokio-import-ok

        let mut fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let instrument = repeated_fill_instrument();
        let id = instrument.id;
        let trade_id = "repeat-cumulative-correction";
        let (mut source, mut fill) = repeated_fill_rows(&fixtures, id, trade_id);
        source["status"] = "executed".into();
        source["initial_count_fp"] = "0.75".into();
        source["remaining_count_fp"] = "0.00".into();
        fill["trade_id"] = fill["fill_id"].clone();
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = id.symbol.as_str().into();
        position["position_fp"] = "0.75".into();
        position["last_updated_ts"] = source["last_update_time"].clone();
        fixtures["balance"]["balance_dollars"] = "99.5500".into();
        let mut snapshot = KalshiExecutionSnapshot {
            orders: vec![serde_json::from_value(source.clone()).unwrap()],
            fills: vec![serde_json::from_value(fill.clone()).unwrap()],
            positions: vec![serde_json::from_value(position.clone()).unwrap()],
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: get_atomic_clock_realtime().get_time_ns(),
        };

        let (listener, address) = bind_recovery_peer().await;
        let (websocket, ws_address) = bind_recovery_peer().await;
        let transport = KalshiDataClientConfig {
            api_key_id: Some("repeat-test".into()),
            private_key: Some(keys::rsa_pkcs8().into()),
            base_url_http: Some(format!("http://{address}").into()),
            base_url_ws: Some(format!("ws://{ws_address}/ws").into()),
            ..Default::default()
        };
        let mut private = stream(&transport);
        private.http = KalshiHttpClient::new_authenticated(&transport).unwrap();
        let (sender, mut events) = mpsc::unbounded_channel();
        private.emitter.set_sender(sender);
        let submitted = repeated_fill_order(&mut private, instrument, &snapshot.orders[0]);
        let client_id = submitted.client_order_id();
        let state = Arc::clone(&private.state);
        state.lock().unwrap().start = submitted.ts_init();
        apply_repeated_fill_snapshot(&private, &snapshot);
        let net = Decimal::new(75, 2);
        let recorded = state.lock().unwrap().orders[&client_id].order.clone();
        assert!(recorded.is_closed());
        assert_eq!(recorded.leaves_qty(), Quantity::from("0.00"));
        assert_eq!(recorded.filled_qty(), Quantity::from("0.75"));
        assert_eq!(state.lock().unwrap().positions[&id], net);
        assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
            matches!(event, ExecutionEvent::Order(OrderEventAny::Filled(fill))
                if fill.trade_id.as_str() == trade_id && fill.last_qty == Quantity::from("0.75"))
        }));
        assert!(events.is_empty());

        source["fill_count_fp"] = "0.74".into();
        fill["count_fp"] = "0.74".into();
        position["position_fp"] = venue_net.into();
        snapshot.orders[0] = serde_json::from_value(source.clone()).unwrap();
        snapshot.fills[0] = serde_json::from_value(fill.clone()).unwrap();
        snapshot.positions[0] = serde_json::from_value(position.clone()).unwrap();
        let error = private
            .prepare_orders(&snapshot, snapshot.ts_init)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "private order fills exceed the venue filled quantity"
        );
        assert!(!error.is::<IncompleteFillCoverage>());

        let (refresh, requests) = mpsc::unbounded_channel();
        let retry_started = Arc::new(Notify::new());
        let release_retry = CancellationToken::new();
        let server = serve_recovery_responses(listener, {
            let refresh = refresh.clone();
            let retry_started = Arc::clone(&retry_started);
            let release_retry = release_retry.clone();
            let balance_reads = AtomicUsize::new(0);
            move |target: String| {
                let path = target.split('?').next().unwrap();
                let balance_read = if path == "/portfolio/balance" {
                    balance_reads.fetch_add(1, Ordering::Relaxed) + 1
                } else {
                    balance_reads.load(Ordering::Relaxed)
                };
                let body = match path {
                    "/account/limits" => fixtures["limits"].clone(),
                    "/account/endpoint_costs" => fixtures["costs"].clone(),
                    "/portfolio/balance" => fixtures["balance"].clone(),
                    "/historical/cutoff" => fixtures["cutoff"].clone(),
                    "/portfolio/orders" => {
                        let mut order = source.clone();
                        if balance_read >= 3 {
                            order["fill_count_fp"] = "0.75".into();
                        }
                        json!({"orders": [order], "cursor": ""})
                    }
                    "/historical/orders" => fixtures["empty_orders"].clone(),
                    "/portfolio/fills" => json!({"fills": [fill], "cursor": ""}),
                    "/historical/fills" => fixtures["empty_fills"].clone(),
                    "/portfolio/positions" if !target.contains("settlement_status=settled") => {
                        let mut position = position.clone();
                        if balance_read >= 3 {
                            position["position_fp"] = "0.75".into();
                        }
                        json!({"market_positions": [position], "event_positions": [], "cursor": ""})
                    }
                    "/portfolio/positions" | "/historical/positions" => {
                        fixtures["empty_positions"].clone()
                    }
                    _ => panic!("unexpected recovery request {target}"),
                };

                if path == "/portfolio/balance" && balance_read == 2 {
                    refresh.send(PrivateStreamCommand::Refresh).unwrap();
                }
                let hold_retry = path == "/portfolio/balance" && balance_read == 3;
                let retry_started = Arc::clone(&retry_started);
                let release_retry = release_retry.clone();
                async move {
                    if hold_retry {
                        retry_started.notify_one();
                        release_retry.cancelled().await;
                    }
                    (200, body)
                }
            }
        });

        let http = tokio::spawn(server); // tokio-import-ok

        let socket = tokio::spawn(async move {
            // tokio-import-ok
            let (socket, _) = websocket.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(socket).await.unwrap();
            while peer.next().await.is_some() {}
        });
        let (ws_client, _wire_events) = KalshiWebSocketClient::new(transport).unwrap();
        ws_client.connect().await.unwrap();
        private.ws_client = ws_client;

        let (_pending, receiver) = mpsc::unbounded_channel();
        let (started, startup) = oneshot::channel();
        let cancellation = CancellationToken::new();
        activate(&private, &cancellation);
        let ready = Arc::clone(&private.ready);
        assert!(ready.load(Ordering::Acquire));
        refresh.send(PrivateStreamCommand::Refresh).unwrap();

        let running = tokio::spawn(private.run(receiver, requests, cancellation.clone(), started)); // tokio-import-ok
        time::timeout(Duration::from_secs(10), async {
            retry_started.notified().await;
            assert!(!ready.load(Ordering::Acquire));
            assert!(events.is_empty());
            {
                let state = state.lock().unwrap();
                assert_eq!(
                    state.orders[&client_id].order.events_ref(),
                    recorded.events_ref()
                );
                assert_eq!(state.positions[&id], net);
            }
            release_retry.cancel();
            startup.await.unwrap().unwrap();
        })
        .await
        .unwrap();
        assert!(ready.load(Ordering::Acquire));
        let mut accounts = 0;
        let mut positions = 0;

        while let Ok(event) = events.try_recv() {
            match event {
                ExecutionEvent::Account(_) => accounts += 1,
                ExecutionEvent::Report(ExecutionReport::Position(position)) => {
                    assert_eq!(position.instrument_id, id);
                    assert_eq!(position.signed_decimal_qty, net);
                    positions += 1;
                }
                other => panic!("unexpected recovery publication: {other:?}"),
            }
        }
        assert_eq!((accounts, positions), (1, 1));
        {
            let state = state.lock().unwrap();
            assert_eq!(
                state.orders[&client_id].order.events_ref(),
                recorded.events_ref()
            );
            assert_eq!(state.positions[&id], net);
        }
        cancellation.cancel();
        running.await.unwrap();
        http.abort();
        socket.abort();
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    #[case::private_first(false)]
    #[case::rest_first(true)]
    #[tokio::test]
    async fn repeated_fill_recovery_progress_and_lifecycle(#[case] rest_first: bool) {
        use std::sync::atomic::AtomicUsize;

        use futures_util::StreamExt;
        use nautilus_common::{
            cache::Cache,
            messages::{ExecutionEvent, ExecutionReport},
        };
        use nautilus_model::{
            enums::OmsType,
            events::OrderEventAny,
            identifiers::{PositionId, TradeId},
            position::Position,
            types::{Money, Quantity},
        };
        use serde_json::{Value, json};

        if !capture_fill_mismatch_logs() {
            return;
        }

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let instrument = repeated_fill_instrument();
        let id = instrument.id;
        let trade_a = if rest_first {
            "repeat-rest-a"
        } else {
            "repeat-private-a"
        };
        let trade_b = format!("{trade_a}-b");
        let (first_order, first_fill) = repeated_fill_rows(&fixtures, id, trade_a);
        let first_at: jiff::Timestamp = first_fill["created_time"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let second_at = first_at
            .checked_add(jiff::SignedDuration::from_secs(1))
            .unwrap();
        let mut second_order = first_order.clone();
        second_order["fill_count_fp"] = "0.80".into();
        second_order["remaining_count_fp"] = "1.20".into();
        let updated_at = second_at
            .checked_add(jiff::SignedDuration::from_secs(3))
            .unwrap();
        second_order["last_update_time"] = json!(updated_at);
        let mut changed_fill = first_fill.clone();
        changed_fill["fee_cost"] = "0.000002".into();
        let mut second_fill = first_fill.clone();
        second_fill["fill_id"] = trade_b.as_str().into();
        second_fill["trade_id"] = "other-wire-trade".into();
        second_fill["count_fp"] = "0.05".into();
        second_fill["fee_cost"] = "0.000003".into();
        second_fill["created_time"] = json!(second_at);

        let listener = RecoveryListener::bind("127.0.0.1:0").await.unwrap();
        let websocket = RecoveryListener::bind("127.0.0.1:0").await.unwrap();
        let transport = KalshiDataClientConfig {
            api_key_id: Some("repeat-test".into()),
            private_key: Some(keys::rsa_pkcs8().into()),
            base_url_http: Some(format!("http://{}", listener.local_addr().unwrap()).into()),
            base_url_ws: Some(format!("ws://{}/ws", websocket.local_addr().unwrap()).into()),
            ws_timeout_secs: 5,
            ..Default::default()
        };
        let pass = Arc::new(AtomicUsize::new(0));
        let server_pass = Arc::clone(&pass);
        let reads = Arc::new(Mutex::new(Vec::new()));
        let fill_replies = Arc::clone(&reads);
        let local_order = serde_json::from_value(first_order.clone()).unwrap();
        let changed_order = serde_json::from_value(second_order.clone()).unwrap();
        let changed = serde_json::from_value(changed_fill.clone()).unwrap();
        let server = serve_recovery(listener, Arc::new(Mutex::new(Vec::new())), move |target| {
            let pass = server_pass.load(Ordering::SeqCst);
            let order = if pass == 0 {
                &first_order
            } else {
                &second_order
            };
            let body = match target.split('?').next().unwrap() {
                "/account/limits" => fixtures["limits"].clone(),
                "/account/endpoint_costs" => fixtures["costs"].clone(),
                "/portfolio/balance" => {
                    let mut balance = fixtures["balance"].clone();
                    balance["balance_dollars"] =
                        if pass == 0 { "99.5500" } else { "99.5200" }.into();
                    balance["updated_ts"] = (second_at.as_second() + 1).into();
                    balance
                }
                "/historical/cutoff" => fixtures["cutoff"].clone(),
                "/portfolio/orders" => json!({"orders": [order], "cursor": ""}),
                "/historical/orders" => fixtures["empty_orders"].clone(),
                "/portfolio/fills" => {
                    let scoped = target.contains("order_id=repeat-order");
                    let fills = if pass == 0 {
                        vec![&first_fill]
                    } else {
                        vec![&changed_fill, &second_fill]
                    };
                    let returned: Vec<_> = fills
                        .iter()
                        .map(|fill| {
                            let id = fill["fill_id"].as_str().unwrap().to_owned();
                            let fee = fill["fee_cost"].as_str().unwrap().parse().unwrap();
                            (id, Money::from_decimal_exact(fee, Currency::USD()).unwrap())
                        })
                        .collect();
                    fill_replies
                        .lock()
                        .unwrap()
                        .push((pass, scoped, target.to_owned(), returned));
                    json!({"fills": fills, "cursor": ""})
                }
                "/historical/fills" => fixtures["empty_fills"].clone(),
                "/portfolio/positions" if !target.contains("settlement_status=settled") => {
                    let mut position = fixtures["positions"]["market_positions"][0].clone();
                    position["ticker"] = id.symbol.as_str().into();
                    position["position_fp"] = order["fill_count_fp"].clone();
                    position["market_exposure_dollars"] =
                        if pass == 0 { "0.450000" } else { "0.480000" }.into();
                    position["realized_pnl_dollars"] = "0.000000".into();
                    position["fees_paid_dollars"] =
                        if pass == 0 { "0.000001" } else { "0.000004" }.into();
                    position["last_updated_ts"] = order["last_update_time"].clone();
                    json!({"market_positions": [position], "event_positions": [], "cursor": ""})
                }
                "/portfolio/positions" | "/historical/positions" => {
                    fixtures["empty_positions"].clone()
                }
                _ => panic!("unexpected request {target}"),
            };
            (200, body)
        });

        let http = tokio::spawn(server); // tokio-import-ok

        let socket = tokio::spawn(async move {
            // tokio-import-ok
            loop {
                let (socket, _) = websocket.accept().await.unwrap();
                let mut ws_client = tokio_tungstenite::accept_async(socket).await.unwrap();
                while ws_client.next().await.is_some() {}
            }
        });

        let connect = || async {
            let (client, receiver) = KalshiWebSocketClient::new(transport.clone()).unwrap();
            client.connect().await.unwrap();
            (client, receiver)
        };
        let mut private = stream(&transport);
        private.http = KalshiHttpClient::new_authenticated(&transport).unwrap();
        let (client, _wire_events) = connect().await;
        private.ws_client = client;
        let order = repeated_fill_order(&mut private, instrument.clone(), &local_order);
        let client_id = order.client_order_id();
        let position_id = PositionId::new(format!("{id}-{}", order.strategy_id()));
        let mut cache = Cache::default();
        cache.add_instrument(instrument.clone().into()).unwrap();
        cache.add_order(order, None, None, false).unwrap();
        let (output, mut events) = tokio::sync::mpsc::unbounded_channel();
        private.emitter.set_sender(output.clone());
        let (pending, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let notice = || KalshiWsEvent::Message {
            generation: 0,
            message: serde_json::from_value(json!({
                "type": "fill",
                "sid": 0,
                "msg": {"trade_id": trade_a, "fill_id": trade_a,
                    "order_id": "repeat-order", "market_ticker": id.symbol.as_str(),
                    "exchange_index": 3, "subaccount": 0,
                    "ts_ms": first_at.as_millisecond()},
            }))
            .unwrap(),
        };

        let mut route = |cache: &mut Cache, cash: Decimal, locked: Decimal| {
            let mut fills = Vec::new();
            let mut accounts = 0;

            while let Ok(event) = events.try_recv() {
                match event {
                    ExecutionEvent::Order(mut event) => {
                        if let OrderEventAny::Filled(fill) = &mut event {
                            fill.position_id = Some(position_id);
                            fills.push(fill.clone());
                        }

                        cache.update_order(&event).unwrap();
                        if let OrderEventAny::Filled(fill) = event {
                            if let Some(mut position) = cache.position_owned(&position_id) {
                                position.apply(&fill);
                                cache.update_position(&position).unwrap();
                            } else {
                                let position = Position::new(&instrument.clone().into(), fill);
                                cache.add_position(&position, OmsType::Netting).unwrap();
                            }
                        }
                    }
                    ExecutionEvent::Account(account) => {
                        assert_eq!(account.account_id, private.emitter.account_id());
                        assert!(account.is_reported);
                        assert!(account.info.is_some());
                        assert_eq!(account.balances[0].total.as_decimal(), cash);
                        assert_eq!(account.balances[0].locked.as_decimal(), locked);
                        accounts += 1;
                    }
                    ExecutionEvent::Report(ExecutionReport::Position(_)) => (),
                    other => panic!("unexpected execution event {other:?}"),
                }
            }

            assert_eq!(accounts, 1);
            fills
        };

        let first = recover_fixture(&private, &mut receiver).await;
        assert!(matches!(first, Ok(RecoveryOutcome::Complete)), "{first:?}");
        assert!(private.ready.load(Ordering::Acquire));
        let fills = route(&mut cache, Decimal::new(9955, 2), Decimal::new(75, 2));
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].trade_id, TradeId::from(trade_a));
        let commission_a = Money::from_decimal_exact(Decimal::new(1, 6), Currency::USD()).unwrap();
        assert_eq!(fills[0].commission, Some(commission_a));
        assert!(fill_mismatch_logs(trade_a).is_empty());
        assert!(fill_mismatch_logs(&trade_b).is_empty());

        let rest = reports::fill(
            &changed,
            &instrument,
            private.emitter.account_id(),
            &changed_order,
            get_atomic_clock_realtime().get_time_ns(),
        )
        .unwrap();
        assert_eq!(rest.client_order_id, Some(client_id));
        assert_eq!(
            cache.client_order_id(&rest.venue_order_id),
            Some(&client_id)
        );
        let admit = |cache: &Cache, omission| {
            let mut state = private.state.lock().unwrap();
            let start = state.start;
            let epoch = state.epoch;
            let session = state.session.clone();
            let reports_admitted = state.reports_admitted;
            state
                .admit_reports(cache, &[], std::slice::from_ref(&rest), omission)
                .unwrap();
            assert_eq!(state.start, start);
            assert_eq!(state.epoch, epoch);
            assert_eq!(state.session, session);
            assert_eq!(state.reports_admitted, reports_admitted);
            assert_eq!(rest.commission.as_decimal(), Decimal::new(2, 6));
        };
        let omitted = HashSet::from([rest.venue_order_id]);
        admit(&cache, Some((&omitted, UnixNanos::default())));
        assert!(fill_mismatch_logs(trade_a).is_empty());

        if rest_first {
            admit(&cache, None);
            assert_fill_mismatch_errors(trade_a, 1);
        }

        pass.store(1, Ordering::SeqCst);
        let second = recover_fixture(&private, &mut receiver).await;
        assert!(
            matches!(second, Ok(RecoveryOutcome::Complete)),
            "{second:?}"
        );
        assert!(private.ready.load(Ordering::Acquire));
        let a_logs = assert_fill_mismatch_errors(trade_a, 1);
        assert!(fill_mismatch_logs(&trade_b).is_empty());
        let cash = Decimal::new(9952, 2);
        let locked = Decimal::new(72, 2);
        let fills = route(&mut cache, cash, locked);
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].trade_id, TradeId::from(trade_b.as_str()));
        assert_eq!(fills[0].last_qty, Quantity::from("0.05"));
        assert_eq!(
            fills[0].commission.unwrap().as_decimal(),
            Decimal::new(3, 6)
        );

        for scoped in [false, true] {
            assert!(
                reads
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(pass, order_scoped, _, returned)| {
                        *pass == 1
                            && *order_scoped == scoped
                            && returned.iter().any(|(id, _)| id == trade_a)
                    })
            );
        }

        if !rest_first {
            admit(&cache, None);
        }
        assert_eq!(fill_mismatch_logs(trade_a), a_logs);

        let position = cache.position_owned(&position_id).unwrap();
        let combined = Money::from_decimal_exact(Decimal::new(4, 6), Currency::USD()).unwrap();
        assert_eq!(position.commissions(), [combined]);
        assert_eq!(position.signed_decimal_qty(), Decimal::new(80, 2));
        let cached = cache.order_owned(&client_id).unwrap();
        assert_eq!(cached.filled_qty(), Quantity::from("0.80"));
        assert!(cached.events_ref().iter().any(|event| matches!(
            event, OrderEventAny::Filled(fill)
                if fill.trade_id == TradeId::from(trade_a) && fill.commission == Some(commission_a)
        )));

        let reopen = get_atomic_clock_realtime().get_time_ns();
        {
            let mut state = private.state.lock().unwrap();
            state
                .barrier
                .lock()
                .unwrap()
                .observe(&cache, private.emitter.account_id());
            state.advance_recovery(reopen);
            assert_eq!(state.start, reopen);
        }
        pending.send(notice()).unwrap();
        pass.store(2, Ordering::SeqCst);
        let third = recover_fixture(&private, &mut receiver).await;
        assert!(matches!(third, Ok(RecoveryOutcome::Complete)), "{third:?}");
        assert!(private.ready.load(Ordering::Acquire));
        assert!(route(&mut cache, cash, locked).is_empty());
        let rewound_start = format!("min_ts={}", first_at.as_second() - 1);
        assert!(
            reads
                .lock()
                .unwrap()
                .iter()
                .any(|(pass, scoped, target, returned)| {
                    *pass == 2
                        && !scoped
                        && target.contains(&rewound_start)
                        && returned.iter().any(|(id, _)| id == trade_a)
                })
        );
        assert_eq!(fill_mismatch_logs(trade_a), a_logs);
        assert!(fill_mismatch_logs(&trade_b).is_empty());

        private.invalidate();
        private.ws_client.stop().await.unwrap();
        let (client, _reconnected_events) = connect().await;
        private.ws_client = client;
        private.state.lock().unwrap().restore(cached.clone());
        pending.send(notice()).unwrap();
        pass.store(3, Ordering::SeqCst);
        let reconnected = recover_fixture(&private, &mut receiver).await;
        assert!(
            matches!(reconnected, Ok(RecoveryOutcome::Complete)),
            "{reconnected:?}"
        );
        assert!(private.ready.load(Ordering::Acquire));
        assert!(route(&mut cache, cash, locked).is_empty());
        let changed_fee = Money::from_decimal_exact(Decimal::new(2, 6), Currency::USD()).unwrap();
        assert!(
            reads
                .lock()
                .unwrap()
                .iter()
                .any(|(pass, scoped, target, returned)| {
                    let query = target.split_once('?').map_or("", |(_, query)| query);
                    let time_bound = |name| {
                        query
                            .split('&')
                            .filter_map(|field| field.split_once('='))
                            .find_map(|(key, value)| {
                                (key == name).then(|| value.parse::<i64>().unwrap())
                            })
                    };
                    *pass == 3
                        && !scoped
                        && time_bound("min_ts").is_none_or(|min| min <= first_at.as_second())
                        && time_bound("max_ts").is_none_or(|max| max >= first_at.as_second())
                        && returned
                            .iter()
                            .any(|(id, fee)| id == trade_a && *fee == changed_fee)
                }),
        );
        assert_eq!(fill_mismatch_logs(trade_a), a_logs);
        assert!(fill_mismatch_logs(&trade_b).is_empty());

        private.ws_client.stop().await.unwrap();
        let mut fresh = stream(&transport);
        fresh.http = KalshiHttpClient::new_authenticated(&transport).unwrap();
        let (client, _fresh_events) = connect().await;
        fresh.ws_client = client;
        fresh.config.exchange_index = 3;
        fresh
            .definitions
            .write()
            .unwrap()
            .insert(id, instrument.clone());
        fresh.instruments.insert(id);
        fresh.emitter.set_sender(output);
        {
            let mut state = fresh.state.lock().unwrap();
            state.restore(cached.clone());
            state
                .seed_positions([(id, position.signed_decimal_qty(), position.ts_last)])
                .unwrap();
        }
        pending.send(notice()).unwrap();
        pass.store(4, Ordering::SeqCst);
        let restarted = recover_fixture(&fresh, &mut receiver).await;
        assert!(
            matches!(restarted, Ok(RecoveryOutcome::Complete)),
            "{restarted:?}"
        );
        assert!(fresh.ready.load(Ordering::Acquire));
        assert!(route(&mut cache, cash, locked).is_empty());
        let fresh_logs = assert_fill_mismatch_errors(trade_a, 2);
        assert_eq!(fresh_logs[1], a_logs[0]);
        assert!(fill_mismatch_logs(&trade_b).is_empty());
        assert_eq!(
            cache.order_ref(&client_id).unwrap().events_ref(),
            cached.events_ref()
        );
        assert_eq!(
            cache.position_owned(&position_id).unwrap().commissions(),
            [combined]
        );
        assert_eq!(
            fresh.state.lock().unwrap().positions[&id],
            Decimal::new(80, 2)
        );

        fresh.ws_client.stop().await.unwrap();
        http.abort();
        socket.abort();
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CorrectedFillRecovery {
        StaleOrderCount,
        ScopedConflict,
        StaleCountWithValidFill,
        ScopedCorrection,
        OrdinaryPartialCount,
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    #[case::stale_order_count(CorrectedFillRecovery::StaleOrderCount, false, false, false)]
    #[case::conflicting_order_scoped_fill(
        CorrectedFillRecovery::ScopedConflict,
        false,
        false,
        false
    )]
    #[case::stale_count_with_valid_fill(
        CorrectedFillRecovery::StaleCountWithValidFill,
        false,
        false,
        false
    )]
    #[case::order_scoped_correction(CorrectedFillRecovery::ScopedCorrection, false, false, false)]
    #[case::external_counterpart(CorrectedFillRecovery::ScopedCorrection, true, false, false)]
    #[case::ordinary_partial_count(
        CorrectedFillRecovery::OrdinaryPartialCount,
        false,
        false,
        false
    )]
    #[case::unrelated_notice(CorrectedFillRecovery::OrdinaryPartialCount, false, true, false)]
    #[case::late_notice_uncached_counterpart(
        CorrectedFillRecovery::ScopedCorrection,
        false,
        false,
        true
    )]
    #[tokio::test]
    async fn private_recovery_delivers_corrected_fill(
        #[case] case: CorrectedFillRecovery,
        #[case] external_counterpart: bool,
        #[case] unrelated_notice: bool,
        #[case] late_notice_uncached_counterpart: bool,
    ) {
        use std::sync::atomic::AtomicUsize;

        use futures_util::StreamExt;
        use nautilus_common::messages::ExecutionEvent;
        use nautilus_model::{
            enums::{OrderSide, OrderType},
            events::{OrderAccepted, OrderEventAny},
            identifiers::{StrategyId, TradeId},
            orders::builder::OrderTestBuilder,
            types::{Price, Quantity},
        };
        use serde_json::{Value, json};

        use self::CorrectedFillRecovery::*;
        use crate::http::parse::parse_instrument;

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let definitions: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut market = definitions["definitions"]["live"]["market"].clone();
        let mut event = definitions["definitions"]["live"]["event"].clone();
        market["exchange_index"] = 3.into();
        event["exchange_index"] = 3.into();
        let instrument = parse_instrument(
            &serde_json::from_value(market).unwrap(),
            &serde_json::from_value(event).unwrap(),
            UnixNanos::from(1),
        )
        .unwrap();
        let id = instrument.id;
        let ticker = id.symbol.as_str();
        let now = jiff::Timestamp::now().as_second();
        let accepted = jiff::Timestamp::from_second(now - 4).unwrap();
        let first_fill = jiff::Timestamp::from_second(now - 3).unwrap();
        let corrected_fill = jiff::Timestamp::from_second(now - 2).unwrap();
        let accepted_at = timestamp(&Field::Value(accepted)).unwrap();
        let corrected_at = timestamp(&Field::Value(corrected_fill)).unwrap();

        let order_row = |client: &str, order: &str, filled: &str, remaining: &str, time| {
            let mut row = fixtures["order"]["order"].clone();
            row["ticker"] = ticker.into();
            row["client_order_id"] = client.into();
            row["order_id"] = order.into();
            row["book_side"] = "bid".into();
            row["yes_price_dollars"] = "0.6000".into();
            row["no_price_dollars"] = "0.4000".into();
            row["initial_count_fp"] = "2.00".into();
            row["fill_count_fp"] = filled.into();
            row["remaining_count_fp"] = remaining.into();
            row["created_time"] = json!(accepted);
            row["last_update_time"] = json!(time);
            row
        };
        let fill_row = |trade: &str, order: &str, qty: &str, time| {
            let mut row = fixtures["fills"]["fills"][0].clone();
            row["ticker"] = ticker.into();
            row["market_ticker"] = ticker.into();
            row["trade_id"] = format!("trade-{trade}").into();
            row["fill_id"] = trade.into();
            row["order_id"] = order.into();
            row["outcome_side"] = "yes".into();
            row["count_fp"] = qty.into();
            row["yes_price_dollars"] = "0.6000".into();
            row["no_price_dollars"] = "0.4000".into();
            row["fee_cost"] = "0.0000".into();
            row["created_time"] = json!(time);
            row
        };
        let unrelated = fill_row("unrelated-fill", "order-a", "0.25", first_fill);
        let mut corrected = fill_row("noticed-fill", "order-a", "0.75", corrected_fill);
        corrected["subaccount_number"] = 0.into();
        let mut mismatched = fill_row("noticed-fill", "order-b", "0.75", corrected_fill);
        mismatched
            .as_object_mut()
            .unwrap()
            .remove("subaccount_number");
        let other = fill_row("other-fill", "order-b", "0.25", corrected_fill);
        let a_empty = order_row("client-a", "order-a", "0.00", "2.00", accepted);
        let a_first = order_row("client-a", "order-a", "0.25", "1.75", first_fill);
        let a_corrected = order_row("client-a", "order-a", "1.00", "1.00", corrected_fill);
        let a_only_corrected = order_row("client-a", "order-a", "0.75", "1.25", corrected_fill);
        let b_empty = order_row("client-b", "order-b", "0.00", "2.00", corrected_fill);
        let mut b_canceled = b_empty.clone();
        b_canceled["status"] = "canceled".into();
        b_canceled["remaining_count_fp"] = "0.00".into();
        let b_stale = order_row("client-b", "order-b", "0.75", "1.25", corrected_fill);
        let mut b_canceled_stale = b_canceled.clone();
        b_canceled_stale["fill_count_fp"] = b_stale["fill_count_fp"].clone();
        let b_stale_with_fill = order_row("client-b", "order-b", "1.00", "1.00", corrected_fill);
        let b_filled = order_row("client-b", "order-b", "0.25", "1.75", corrected_fill);
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = ticker.into();
        position["realized_pnl_dollars"] = "0.0000".into();
        position["fees_paid_dollars"] = "0.0000".into();
        position["last_updated_ts"] = json!(corrected_fill);
        let mut balance = fixtures["balance"].clone();
        balance["balance_dollars"] = "100.0000".into();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let websocket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let transport = KalshiDataClientConfig {
            api_key_id: Some("fill-recovery-test".into()),
            private_key: Some(keys::rsa_pkcs8().into()),
            base_url_http: Some(format!("http://{}", listener.local_addr().unwrap()).into()),
            base_url_ws: Some(format!("ws://{}/ws", websocket.local_addr().unwrap()).into()),
            ws_timeout_secs: 5,
            ..Default::default()
        };
        let pass = Arc::new(AtomicUsize::new(0));
        let current_pass = Arc::clone(&pass);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (pending, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let late_notice = pending.clone();
        let fill_notice = move |fill, venue| KalshiWsEvent::Message {
            generation: 0,
            message: serde_json::from_value(json!({
                "type": "fill",
                "sid": 0,
                "msg": {"trade_id": fill, "fill_id": fill,
                    "order_id": venue, "market_ticker": id.symbol.as_str(),
                    "exchange_index": 3, "subaccount": 0,
                    "ts_ms": corrected_fill.as_millisecond() + 1},
            }))
            .unwrap(),
        };
        let server = serve_recovery(listener, Arc::clone(&requests), move |target| {
            let pass = current_pass.load(Ordering::SeqCst);
            let body = match target.split('?').next().unwrap() {
                "/account/limits" => fixtures["limits"].clone(),
                "/account/endpoint_costs" => fixtures["costs"].clone(),
                "/portfolio/balance" => balance.clone(),
                "/historical/cutoff" => fixtures["cutoff"].clone(),
                "/portfolio/orders" => {
                    let a = match (pass, case) {
                        (_, OrdinaryPartialCount) => &a_corrected,
                        (0, StaleOrderCount) => &a_first,
                        (0, _) => &a_empty,
                        (_, StaleOrderCount) => &a_corrected,
                        (_, _) => &a_only_corrected,
                    };

                    let b = match (pass, case) {
                        (_, OrdinaryPartialCount) => &b_filled,
                        (2, _) if late_notice_uncached_counterpart => &b_canceled_stale,
                        (0, _) | (1, StaleOrderCount) | (1..=2, ScopedCorrection) => &b_stale,
                        (1, StaleCountWithValidFill) => &b_stale_with_fill,
                        (1.., ScopedConflict) | (2.., StaleCountWithValidFill) => &b_filled,
                        _ if late_notice_uncached_counterpart => &b_canceled,
                        _ => &b_empty,
                    };
                    json!({"orders": [a, b], "cursor": ""})
                }
                "/historical/orders" => fixtures["empty_orders"].clone(),
                "/portfolio/fills" if target.contains("order_id=order-b") => {
                    let fills = match (pass, case) {
                        (0, ScopedConflict) => vec![&mismatched],
                        (1, ScopedConflict) => vec![&mismatched, &other],
                        (1, StaleCountWithValidFill) => vec![&other],
                        _ => Vec::new(),
                    };
                    json!({"fills": fills, "cursor": ""})
                }
                "/portfolio/fills" if target.contains("order_id=order-a") => {
                    if pass == 1 && late_notice_uncached_counterpart {
                        late_notice
                            .send(fill_notice("noticed-fill", "order-a"))
                            .unwrap();
                    }

                    let fills = match (pass, case) {
                        (0, OrdinaryPartialCount | StaleOrderCount) => vec![&unrelated],
                        (0, _) => Vec::new(),
                        (_, StaleOrderCount) => vec![&unrelated, &corrected],
                        (_, _) => vec![&corrected],
                    };
                    json!({"fills": fills, "cursor": ""})
                }
                "/portfolio/fills" => {
                    let fills = match (pass, case) {
                        (0, OrdinaryPartialCount) => vec![&unrelated, &other],
                        (_, OrdinaryPartialCount) => vec![&unrelated, &corrected, &other],
                        (0, StaleOrderCount) => vec![&unrelated, &mismatched],
                        (0, _) => vec![&mismatched],
                        (_, ScopedConflict | StaleCountWithValidFill) => vec![&corrected, &other],
                        (_, StaleOrderCount) => vec![&unrelated, &corrected],
                        (1 | 3, ScopedCorrection) => vec![&mismatched],
                        (_, ScopedCorrection) => Vec::new(),
                    };
                    json!({"fills": fills, "cursor": ""})
                }
                "/historical/fills" => fixtures["empty_fills"].clone(),
                "/portfolio/positions" if !target.contains("settlement_status=settled") => {
                    let mut position = position.clone();
                    position["position_fp"] = match (pass, case) {
                        (0, OrdinaryPartialCount | StaleOrderCount) => "0.25",
                        (_, OrdinaryPartialCount) => "1.25",
                        (0, StaleCountWithValidFill) => "0.75",
                        (0, _) => "0.00",
                        (_, ScopedCorrection) => "0.75",
                        (_, _) => "1.00",
                    }
                    .into();
                    json!({"market_positions": [position], "event_positions": [], "cursor": ""})
                }
                "/portfolio/positions" | "/historical/positions" => {
                    fixtures["empty_positions"].clone()
                }
                _ => panic!("unexpected request {target}"),
            };
            (200, body)
        });

        let http = tokio::spawn(server); // tokio-import-ok

        let socket = tokio::spawn(async move {
            // tokio-import-ok
            let (socket, _) = websocket.accept().await.unwrap();
            let mut ws_client = tokio_tungstenite::accept_async(socket).await.unwrap();
            while ws_client.next().await.is_some() {}
        });

        let mut private = stream(&transport);
        private.http = KalshiHttpClient::new_authenticated(&transport).unwrap();
        let (ws_client, _transport_events) = KalshiWebSocketClient::new(transport).unwrap();
        ws_client.connect().await.unwrap();
        private.ws_client = ws_client;
        private.config.exchange_index = 3;
        private.definitions.write().unwrap().insert(id, instrument);
        private.instruments.insert(id);
        {
            let mut state = private.state.lock().unwrap();
            state.start = accepted_at;

            for (client, venue) in [("client-a", "order-a"), ("client-b", "order-b")] {
                if late_notice_uncached_counterpart && client == "client-b" {
                    continue;
                }

                let strategy = if external_counterpart && client == "client-b" {
                    StrategyId::external()
                } else {
                    StrategyId::from("S-001")
                };
                let mut order = OrderTestBuilder::new(OrderType::Limit)
                    .strategy_id(strategy)
                    .instrument_id(id)
                    .trader_id(private.emitter.trader_id())
                    .client_order_id(client.into())
                    .side(OrderSide::Buy)
                    .quantity(Quantity::from("2.00"))
                    .price(Price::from("0.6000"))
                    .build();
                order
                    .apply(OrderEventAny::Accepted(OrderAccepted::new(
                        order.trader_id(),
                        order.strategy_id(),
                        id,
                        order.client_order_id(),
                        venue.into(),
                        private.emitter.account_id(),
                        UUID4::new(),
                        accepted_at,
                        accepted_at,
                        false,
                        None,
                    )))
                    .unwrap();
                state.restore(order);
            }
        }

        let (output, mut events) = tokio::sync::mpsc::unbounded_channel();
        private.emitter.set_sender(output);

        if !late_notice_uncached_counterpart && (case != OrdinaryPartialCount || unrelated_notice) {
            let (fill, venue) = if unrelated_notice {
                ("other-fill", "order-b")
            } else {
                ("noticed-fill", "order-a")
            };
            pending.send(fill_notice(fill, venue)).unwrap();
        }

        let mut drain_fills = || {
            std::iter::from_fn(|| events.try_recv().ok())
                .filter_map(|event| match event {
                    ExecutionEvent::Order(OrderEventAny::Filled(fill)) => Some(fill),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        if !late_notice_uncached_counterpart {
            let first = recover_fixture(&private, &mut receiver).await;
            let fills = drain_fills();

            if case == OrdinaryPartialCount {
                assert!(first.unwrap_err().is::<IncompleteFillCoverage>());
                assert!(fills.is_empty());

                pass.store(1, Ordering::SeqCst);
                let caught_up = recover_fixture(&private, &mut receiver).await;
                assert!(
                    matches!(caught_up, Ok(RecoveryOutcome::Complete)),
                    "{caught_up:?}"
                );
                let fills = drain_fills();
                assert_eq!(fills.len(), 3);
                for (fill, (trade, venue, qty)) in fills.iter().zip([
                    ("unrelated-fill", "order-a", "0.25"),
                    ("noticed-fill", "order-a", "0.75"),
                    ("other-fill", "order-b", "0.25"),
                ]) {
                    assert_eq!(fill.trade_id, TradeId::from(trade));
                    assert_eq!(fill.venue_order_id, VenueOrderId::from(venue));
                    assert_eq!(fill.last_qty, Quantity::from(qty));
                }

                assert!(matches!(
                    recover_fixture(&private, &mut receiver).await,
                    Ok(RecoveryOutcome::Complete)
                ));
                assert!(drain_fills().is_empty());
                private.ws_client.stop().await.unwrap();
                http.abort();
                socket.abort();
                return;
            }

            if case == StaleOrderCount {
                assert_eq!(
                    fills.len(),
                    1,
                    "expected the unrelated fill on pass 1: {first:?}"
                );
                assert_eq!(fills[0].trade_id, TradeId::from("unrelated-fill"));
                assert!(matches!(first, Ok(RecoveryOutcome::Incomplete(_))));
            } else {
                assert!(fills.is_empty());
            }

            if case == StaleCountWithValidFill {
                let still_disputed = recover_fixture(&private, &mut receiver).await.unwrap_err();
                assert!(
                    still_disputed
                        .to_string()
                        .contains("Kalshi account changed during recovery")
                );
                assert!(!still_disputed.is::<RecoveryContextError>());
                assert!(drain_fills().is_empty());
            }
        }

        requests.lock().unwrap().clear();
        pass.store(1, Ordering::SeqCst);
        let retry = recover_fixture(&private, &mut receiver).await;
        let fills = drain_fills();
        assert_eq!(
            requests.lock().unwrap().iter().any(|target| {
                target.starts_with("/portfolio/fills?") && target.contains("order_id=order-b")
            }),
            !late_notice_uncached_counterpart
        );
        let expect_b_fill = matches!(case, ScopedConflict | StaleCountWithValidFill);
        assert_eq!(
            fills.len(),
            1 + usize::from(expect_b_fill),
            "retry: {retry:?}"
        );
        let fill = fills
            .iter()
            .find(|fill| fill.trade_id == TradeId::from("noticed-fill"))
            .unwrap();
        assert_eq!(fill.client_order_id, ClientOrderId::from("client-a"));
        assert_eq!(fill.venue_order_id, VenueOrderId::from("order-a"));
        assert_eq!(fill.last_qty, Quantity::from("0.75"));
        assert_eq!(fill.ts_event, corrected_at);

        if expect_b_fill {
            assert!(fills.iter().any(|fill| {
                fill.trade_id == TradeId::from("other-fill")
                    && fill.client_order_id == ClientOrderId::from("client-b")
                    && fill.venue_order_id == VenueOrderId::from("order-b")
                    && fill.last_qty == Quantity::from("0.25")
            }));
        }

        if case == ScopedConflict {
            assert!(matches!(retry, Ok(RecoveryOutcome::Complete)));
        } else {
            assert!(
                matches!(retry, Ok(RecoveryOutcome::Incomplete(_))),
                "{retry:?}"
            );
            assert!(!private.ready.load(Ordering::Acquire));
        }

        if case == ScopedCorrection {
            assert!(requests.lock().unwrap().iter().any(|target| {
                target.starts_with("/portfolio/fills?") && target.contains("order_id=order-a")
            }));
        }

        requests.lock().unwrap().clear();
        pass.store(2, Ordering::SeqCst);

        if case == ScopedCorrection {
            let still_stale = recover_fixture(&private, &mut receiver).await;
            assert!(
                matches!(still_stale, Ok(RecoveryOutcome::Incomplete(_))),
                "{still_stale:?}"
            );
            assert!(drain_fills().is_empty());
            assert!(!private.ready.load(Ordering::Acquire));
            pass.store(3, Ordering::SeqCst);
        }

        let caught_up = recover_fixture(&private, &mut receiver).await;
        assert!(
            matches!(caught_up, Ok(RecoveryOutcome::Complete)),
            "{caught_up:?}"
        );
        assert!(private.ready.load(Ordering::Acquire));
        assert!(!private.state.lock().unwrap().has_market_notice(id));
        assert!(drain_fills().is_empty());

        if case == ScopedCorrection {
            assert!(!requests.lock().unwrap().iter().any(|target| {
                target.starts_with("/portfolio/fills?") && target.contains("order_id=order-a")
            }));
            pass.store(4, Ordering::SeqCst);
            assert!(matches!(
                recover_fixture(&private, &mut receiver).await,
                Ok(RecoveryOutcome::Complete)
            ));
            assert!(drain_fills().is_empty());
        }

        private.ws_client.stop().await.unwrap();
        http.abort();
        socket.abort();
    }

    #[derive(Clone, Copy)]
    enum HeldReadEvent {
        Notice,
        MalformedThenNotice,
        MalformedThenNoticeWithMarketError,
        Error,
        Ready,
        Closed,
        #[cfg(not(all(feature = "simulation", madsim)))]
        PeerClose,
    }

    async fn bind_recovery_peer() -> (RecoveryListener, std::net::SocketAddr) {
        use std::net::SocketAddr;

        #[cfg(all(feature = "simulation", madsim))]
        let port = {
            static NEXT_PORT: std::sync::atomic::AtomicU16 =
                std::sync::atomic::AtomicU16::new(44_000);
            NEXT_PORT.fetch_add(1, Ordering::Relaxed)
        };
        #[cfg(not(all(feature = "simulation", madsim)))]
        let port = 0;
        let address = SocketAddr::from(([127, 0, 0, 1], port));
        let listener = RecoveryListener::bind(address).await.unwrap();
        #[cfg(not(all(feature = "simulation", madsim)))]
        let address = listener.local_addr().unwrap();
        (listener, address)
    }

    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
    async fn held_recovery_read_preserves_rewind_for_second_pending_market() {
        use futures_util::poll;
        use nautilus_model::{
            enums::OrderType,
            orders::builder::OrderTestBuilder,
            types::{Price, Quantity},
        };
        use nautilus_network::dst::task;
        use serde_json::{Value, json};

        time::timeout(Duration::from_secs(10), async {
            let (listener, address) = bind_recovery_peer().await;
            let transport = KalshiDataClientConfig {
                api_key_id: Some("held-recovery".into()),
                private_key: Some(keys::rsa_pkcs8().into()),
                base_url_http: Some(format!("http://{address}").into()),
                ..Default::default()
            };
            let mut private = stream(&transport);
            private.http = KalshiHttpClient::new_authenticated(&transport).unwrap();
            private.config.exchange_index = 2;

            let fixtures: Value =
                serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
            let account: Value =
                serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
            let messages: Value =
                serde_json::from_str(include_str!("../../test_data/websocket_messages.json"))
                    .unwrap();
            let mut position = messages["position_notice"].clone();
            let start = UnixNanos::from(1_792_800_000_000_000_000);
            let order_start = UnixNanos::from(1_792_700_000_000_000_000);
            let (first, second) = {
                let mut state = private.state.lock().unwrap();

                for key in ["live", "settled"] {
                    position["msg"]["market_ticker"] =
                        fixtures["definitions"][key]["market"]["ticker"].clone();
                    state
                        .notice(&serde_json::from_value(position.clone()).unwrap(), false, None)
                        .unwrap();
                }

                // Use the map's iteration order to hold the first lookup for either fixture
                let mut pending = state.notices_positions.keys().copied();
                let first = pending.next().unwrap();
                let second = pending.next().unwrap();
                let order = OrderTestBuilder::new(OrderType::Limit)
                    .instrument_id(second)
                    .quantity(Quantity::from("1.00"))
                    .price(Price::from("0.600000"))
                    .ts_init(order_start)
                    .build();
                state.restore(order);
                state.start = start;
                (first, second)
            };
            let blocked = Arc::new(tokio::sync::Notify::new());
            let resume = CancellationToken::new();

            let server = task::spawn(serve_recovery_responses(listener, {
                let blocked = Arc::clone(&blocked);
                let resume = resume.clone();
                move |target: String| {
                    let path = target.split('?').next().unwrap();
                    let ticker = path.strip_prefix("/markets/");
                    let body = match path {
                        "/account/limits" => account["limits"].clone(),
                        "/account/endpoint_costs" => account["costs"].clone(),
                        _ => {
                            let market = ["live", "settled"]
                                .into_iter()
                                .map(|key| &fixtures["definitions"][key]["market"])
                                .find(|market| ticker == market["ticker"].as_str())
                                .unwrap_or_else(|| panic!("unexpected scoping request {target}"));
                            json!({"market": market})
                        }
                    };
                    let hold = ticker == Some(first.symbol.as_str());
                    let blocked = Arc::clone(&blocked);
                    let resume = resume.clone();
                    async move {
                        if hold {
                            blocked.notify_one();
                            resume.cancelled().await;
                        }
                        (200, body)
                    }
                }
            }));

            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let mut notices = RecoveryNotices::default();
            let mut scoping = Box::pin(private.scope_position_notices(&mut receiver, &mut notices));
            tokio::select! {
                biased;
                result = &mut scoping => panic!("scoping finished before the held read: {result:?}"),
                () = blocked.notified() => {},
            }
            let mut fill = messages["fill"].clone();
            let fill_start = UnixNanos::from(1_792_750_000_000_000_000);
            fill["msg"]["market_ticker"] = second.symbol.as_str().into();
            fill["msg"]["order_id"] = "external-order".into();
            fill["msg"]["ts"] = (fill_start.as_u64() / 1_000_000_000).into();
            sender
                .send(KalshiWsEvent::Message {
                    generation: 1,
                    message: serde_json::from_value(fill).unwrap(),
                })
                .unwrap();

            assert!(poll!(scoping.as_mut()).is_pending());
            {
                let state = private.state.lock().unwrap();
                assert!(state.has_fill_notice(second));
                assert_eq!(state.start, fill_start);
            }
            resume.cancel();
            scoping.await.unwrap();
            assert_eq!(private.state.lock().unwrap().start, order_start);
            assert!(notices.received());
            server.abort();
        })
        .await
        .unwrap();
    }

    #[rstest]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        case::position_scope_peer_close("/markets/", true, HeldReadEvent::PeerClose)
    )]
    #[case::position_scope_notice("/markets/", true, HeldReadEvent::Notice)]
    #[case::position_scope_malformed_notice("/markets/", true, HeldReadEvent::MalformedThenNotice)]
    #[case::position_scope_market_error_takes_precedence(
        "/markets/",
        true,
        HeldReadEvent::MalformedThenNoticeWithMarketError
    )]
    #[case::settlement_market_notice("/markets/", false, HeldReadEvent::Notice)]
    #[case::settlement_counts_notice("/portfolio/settlements", false, HeldReadEvent::Notice)]
    #[case::definition_notice("/events/", false, HeldReadEvent::Notice)]
    #[case::definition_notice_after_malformed(
        "/events/",
        false,
        HeldReadEvent::MalformedThenNotice
    )]
    #[case::position_scope_transport_drop("/markets/", true, HeldReadEvent::Error)]
    #[case::settlement_market_transport_drop("/markets/", false, HeldReadEvent::Ready)]
    #[case::settlement_counts_transport_drop("/portfolio/settlements", false, HeldReadEvent::Error)]
    #[case::definition_transport_drop("/events/", false, HeldReadEvent::Closed)]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
    async fn held_recovery_read_services_private_receiver(
        #[case] held_path: &'static str,
        #[case] scoping: bool,
        #[case] incoming: HeldReadEvent,
    ) {
        #[cfg(not(all(feature = "simulation", madsim)))]
        use futures_util::StreamExt;
        use futures_util::poll;
        use nautilus_network::dst::task;
        use serde_json::{Value, json};

        use crate::http::error::KalshiHttpError;

        time::timeout(Duration::from_secs(10), async {
            let definitions: Value =
                serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
            let market = &definitions["definitions"]["settled"]["market"];
            let id = crate::common::parse::parse_instrument_id(market["ticker"].as_str().unwrap())
                .unwrap();
            let mut fixtures: Value =
                serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
            fixtures["balance"]["balance_dollars"] = "1.0001".into();
            let mut position = fixtures["positions"]["market_positions"][0].clone();
            position["ticker"] = market["ticker"].clone();
            position["exchange_index"] = 2.into();
            position["position_fp"] = "0.00".into();
            let snapshot = KalshiExecutionSnapshot {
                orders: Vec::new(),
                fills: Vec::new(),
                positions: Vec::new(),
                positions_settled: vec![serde_json::from_value(position.clone()).unwrap()],
                cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
                lookback_start: None,
                ts_init: UnixNanos::from(1),
            };

            let blocked = Arc::new(tokio::sync::Notify::new());
            let resume = CancellationToken::new();
            let market_reply = json!({"market": market});
            let event_reply =
                json!({"event": definitions["definitions"]["settled"]["event"], "markets": []});
            let positions_reply =
                json!({"market_positions": [position], "event_positions": [], "cursor": ""});
            let (listener, http_address) = bind_recovery_peer().await;
            #[cfg(not(all(feature = "simulation", madsim)))]
            let (websocket, ws_address) = bind_recovery_peer().await;
            let server = serve_recovery_responses(listener, {
                let blocked = Arc::clone(&blocked);
                let resume = resume.clone();
                move |target: String| {
                    let path = target.split('?').next().unwrap();
                    let body = match path {
                        "/account/limits" => &fixtures["limits"],
                        "/account/endpoint_costs" => &fixtures["costs"],
                        "/portfolio/balance" => &fixtures["balance"],
                        "/historical/cutoff" => &fixtures["cutoff"],
                        "/portfolio/orders" | "/historical/orders" => &fixtures["empty_orders"],
                        "/portfolio/fills" | "/historical/fills" => &fixtures["empty_fills"],
                        "/portfolio/positions"
                            if target.contains("settlement_status=settled") =>
                        {
                            &positions_reply
                        }
                        "/portfolio/positions" | "/historical/positions" => &fixtures["empty_positions"],
                        "/portfolio/settlements" => &fixtures["empty_settlements"],
                        _ if path.starts_with("/markets/") => &market_reply,
                        _ if path.starts_with("/events/") => &event_reply,
                        _ if path.starts_with("/series/") => &definitions["series"],
                        _ => panic!("unexpected recovery request {target}"),
                    }
                    .clone();
                    let hold = path.starts_with(held_path);
                    let blocked = Arc::clone(&blocked);
                    let resume = resume.clone();
                    async move {
                        if hold {
                            blocked.notify_one();
                            resume.cancelled().await;

                            if matches!(incoming, HeldReadEvent::MalformedThenNoticeWithMarketError) {
                                return (400, json!({}));
                            }
                        }
                        (200, body)
                    }
                }
            });

            let transport = KalshiDataClientConfig {
                api_key_id: Some("held-recovery".into()),
                private_key: Some(keys::rsa_pkcs8().into()),
                base_url_http: Some(format!("http://{http_address}").into()),
                #[cfg(not(all(feature = "simulation", madsim)))]
                base_url_ws: Some(format!("ws://{ws_address}/ws").into()),
                ..Default::default()
            };

            let http = task::spawn(server);
            #[cfg(not(all(feature = "simulation", madsim)))]
            let close_peer = CancellationToken::new();
            #[cfg(not(all(feature = "simulation", madsim)))]
            let socket = task::spawn({
                let close_peer = close_peer.clone();
                async move {
                    let (socket, _) = websocket.accept().await.unwrap();
                    let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();

                    loop {
                        tokio::select! {
                            () = close_peer.cancelled() => {
                                socket.close(None).await.unwrap();
                                break;
                            }
                            frame = socket.next() => {
                                if frame.is_none() {
                                    break;
                                }
                            }
                        }
                    }
                }
            });

            let mut private = stream(&transport);
            private.http = KalshiHttpClient::new_authenticated(&transport).unwrap();
            #[cfg(not(all(feature = "simulation", madsim)))]
            let (ws_client, mut transport_events) = KalshiWebSocketClient::new(transport).unwrap();
            #[cfg(not(all(feature = "simulation", madsim)))]
            if scoping {
                ws_client.connect_private().await.unwrap();
                private.ws_client = ws_client.clone();
            }
            private.config.exchange_index = 2;
            let (output, _events) = tokio::sync::mpsc::unbounded_channel();
            private.emitter.set_sender(output);

            let messages: Value =
                serde_json::from_str(include_str!("../../test_data/websocket_messages.json"))
                    .unwrap();
            let mut notice = messages["position_notice"].clone();
            notice["msg"]["market_ticker"] = id.symbol.as_str().into();
            notice["msg"]["position_fp"] = "0.75".into();
            notice["msg"]["volume_fp"] = "0.00".into();
            notice["msg"]["realized_pnl_dollars"] = "-0.070007".into();
            notice["msg"]["fees_paid_dollars"] = "0.040004".into();

            let session = {
                let mut state = private.state.lock().unwrap();
                if scoping || held_path == "/portfolio/settlements" {
                    state.notice(&serde_json::from_value(notice.clone()).unwrap(), false, None)
                        .unwrap();
                }

                if held_path != "/portfolio/settlements" {
                    let net = if scoping { Decimal::ZERO } else { Decimal::ONE };
                    state.positions.insert(id, net);
                }
                state.session.clone()
            };

            let mut notices = RecoveryNotices::default();
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            #[cfg(not(all(feature = "simulation", madsim)))]
            if matches!(incoming, HeldReadEvent::PeerClose) {
                assert!(matches!(
                    transport_events.recv().await,
                    Some(KalshiWsEvent::Ready { .. })
                ));
                receiver = transport_events;
            }
            let mut recovery = Box::pin(async {
                if scoping {
                    #[cfg(not(all(feature = "simulation", madsim)))]
                    match recover_fixture(&private, &mut receiver).await? {
                        RecoveryOutcome::Complete => Ok(()),
                        RecoveryOutcome::Incomplete(e) => Err(e),
                    }
                    // The simulated network supports HTTP, while Kalshi's WebSocket needs Sockudo
                    #[cfg(all(feature = "simulation", madsim))]
                    {
                        private.scope_position_notices(&mut receiver, &mut notices).await?;
                        let collected = private
                            .collect(&mut receiver, &private.config.account_query(), &mut notices)
                            .await?;
                        let (_, orders) = private
                            .prepare(
                                &mut receiver,
                                &mut notices,
                                &collected.snapshot,
                                collected.started_at,
                            )
                            .await?;
                        private.state.lock().unwrap().check_recovery_notices(
                            &collected.snapshot,
                            &orders.plans,
                            &notices,
                            collected.notices_cutoff,
                        )
                    }
                } else {
                    private
                        .prepare(&mut receiver, &mut notices, &snapshot, snapshot.ts_init)
                        .await
                        .map(|_| ())
                }
            });
            tokio::select! {
                biased;
                result = &mut recovery => panic!("recovery finished before the held read: {result:?}"),
                () = blocked.notified() => {},
            }
            assert!(private.ready.load(Ordering::Acquire));

            match incoming {
                HeldReadEvent::Notice
                | HeldReadEvent::MalformedThenNotice
                | HeldReadEvent::MalformedThenNoticeWithMarketError => {
                    if !matches!(incoming, HeldReadEvent::Notice) {
                        let mut malformed = notice.clone();
                        malformed["msg"]["market_ticker"] = Value::Null;
                        sender
                            .send(KalshiWsEvent::Message {
                                generation: 1,
                                message: serde_json::from_value(malformed).unwrap(),
                            })
                            .unwrap();
                    }

                    if scoping && !matches!(incoming, HeldReadEvent::Notice) {
                        notice["msg"]["market_ticker"] = "MARKET-AFTER-MALFORMED".into();
                    }
                    let notice_id = crate::common::parse::parse_instrument_id(
                        notice["msg"]["market_ticker"].as_str().unwrap(),
                    )
                    .unwrap();
                    notice["msg"]["position_fp"] = "0.00".into();
                    sender
                        .send(KalshiWsEvent::Message {
                            generation: 1,
                            message: serde_json::from_value(notice).unwrap(),
                        })
                        .unwrap();

                    assert!(poll!(recovery.as_mut()).is_pending());
                    assert!(!private.ready.load(Ordering::Acquire));
                    {
                        let state = private.state.lock().unwrap();
                        assert_ne!(state.session, session);
                        assert!(state.notices_positions.contains_key(&notice_id));
                    }

                    match incoming {
                        HeldReadEvent::Notice if scoping => {
                            resume.cancel();
                            recovery.as_mut().await.unwrap();
                            #[cfg(not(all(feature = "simulation", madsim)))]
                            {
                                assert!(private.ready.load(Ordering::Acquire));
                                let state = private.state.lock().unwrap();
                                assert!(!state.has_market_notice(id));
                                assert!(state.barrier.lock().unwrap().sealed(id));
                            }
                        }
                        HeldReadEvent::MalformedThenNotice => {
                            resume.cancel();
                            assert_eq!(
                                recovery.as_mut().await.unwrap_err().to_string(),
                                "private position notification lacks market identity"
                            );
                        }
                        HeldReadEvent::MalformedThenNoticeWithMarketError => {
                            resume.cancel();
                            let e = recovery.as_mut().await.unwrap_err();
                            assert!(matches!(
                                e.downcast_ref::<KalshiHttpError>(),
                                Some(KalshiHttpError::Http { status: 400, .. })
                            ), "{e:#}");
                        }
                        _ => {}
                    }
                }
                HeldReadEvent::Error | HeldReadEvent::Ready | HeldReadEvent::Closed => {
                    match incoming {
                        HeldReadEvent::Error => sender
                            .send(KalshiWsEvent::Error {
                                generation: 1,
                                message: "transport lost".into(),
                            })
                            .unwrap(),
                        HeldReadEvent::Ready => {
                            sender.send(KalshiWsEvent::Ready { generation: 2 }).unwrap();
                        }
                        HeldReadEvent::Closed => drop(sender),
                        _ => unreachable!(),
                    }
                    assert_eq!(
                        recovery.as_mut().await.unwrap_err().to_string(),
                        "private transport changed during recovery"
                    );
                    assert!(!private.ready.load(Ordering::Acquire));
                    assert_ne!(private.state.lock().unwrap().session, session);
                }
                #[cfg(not(all(feature = "simulation", madsim)))]
                HeldReadEvent::PeerClose => {
                    close_peer.cancel();
                    assert_eq!(
                        recovery.as_mut().await.unwrap_err().to_string(),
                        "private transport changed during recovery"
                    );
                    assert!(!resume.is_cancelled());
                    assert!(!private.ready.load(Ordering::Acquire));
                    assert_ne!(private.state.lock().unwrap().session, session);
                }
            }

            drop(recovery);

            if !scoping
                && matches!(
                    incoming,
                    HeldReadEvent::Notice | HeldReadEvent::MalformedThenNotice
                )
            {
                assert!(notices.received());
            }
            #[cfg(not(all(feature = "simulation", madsim)))]
            {
                ws_client.stop().await.unwrap();
                socket.abort();
            }
            http.abort();
        })
        .await
        .unwrap();
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    #[case::transport_epoch(false)]
    #[case::settlement_signature(true)]
    #[tokio::test]
    async fn failed_recovery_publishes_no_account_state(#[case] settlement: bool) {
        use futures_util::StreamExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        tokio::time::timeout(Duration::from_secs(15), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let http_address = listener.local_addr().unwrap();
            let websocket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let ws_address = websocket.local_addr().unwrap();
            let blocked = Arc::new(tokio::sync::Notify::new());
            let resume = Arc::new(tokio::sync::Notify::new());
            let reached = Arc::clone(&blocked);
            let release = Arc::clone(&resume);
            let mut fixtures: serde_json::Value = serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
            fixtures["balance"]["balance_dollars"] = "1.0001".into();
            let definitions: serde_json::Value = serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
            let market_json = &definitions["definitions"]["settled"]["market"];
            let market: crate::http::models::Market = serde_json::from_value(market_json.clone()).unwrap();
            let event = serde_json::from_value(definitions["definitions"]["settled"]["event"].clone()).unwrap();
            let instrument = crate::http::parse::parse_instrument(&market, &event, UnixNanos::from(1)).unwrap();
            let id = instrument.id;
            let settled_at = timestamp(&market.settlement_ts).unwrap();
            let mut position = fixtures["positions"]["market_positions"][0].clone();
            position["ticker"] = market.ticker.clone().into();
            position["position_fp"] = "0.00".into();
            position["exchange_index"] = 2.into();
            let settled_positions = serde_json::json!({"market_positions": [position], "event_positions": [], "cursor": ""});
            let market_reply = serde_json::json!({"market": market_json});

            let http = tokio::spawn(async move { // tokio-import-ok
                let mut paused = false;

                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(socket.read_u8().await.unwrap());
                    }

                    let request = String::from_utf8(request).unwrap();
                    let target = request.lines().next().unwrap().split_whitespace().nth(1).unwrap();
                    let path = target.split('?').next().unwrap();

                    let body = match path {
                        "/account/limits" => &fixtures["limits"],
                        "/account/endpoint_costs" => &fixtures["costs"],
                        "/portfolio/balance" => &fixtures["balance"],
                        "/historical/cutoff" => &fixtures["cutoff"],
                        "/portfolio/orders" | "/historical/orders" => {
                            if !paused {
                                paused = true;
                                reached.notify_one();
                                release.notified().await;
                            }

                            &fixtures["empty_orders"]
                        }
                        "/portfolio/fills" | "/historical/fills" => &fixtures["empty_fills"],
                        "/portfolio/positions" if settlement && target.contains("settlement_status=settled") => &settled_positions,
                        "/portfolio/positions" | "/historical/positions" => &fixtures["empty_positions"],
                        _ if settlement && path.starts_with("/markets/") => &market_reply,
                        _ => panic!("unexpected request {target}"),
                    }.to_string();

                    let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
                    socket.write_all(response.as_bytes()).await.unwrap();
                }
            });

            let sockets = tokio::spawn(async move { // tokio-import-ok

                loop {
                    let (socket, _) = websocket.accept().await.unwrap();
                    let mut ws_client = tokio_tungstenite::accept_async(socket).await.unwrap();
                    while ws_client.next().await.is_some() {}
                }
            });

            let transport = KalshiDataClientConfig {
                api_key_id: Some("epoch-test".into()),
                private_key: Some(keys::rsa_pkcs8().into()),
                base_url_http: Some(format!("http://{http_address}").into()),
                base_url_ws: Some(format!("ws://{ws_address}/ws").into()),
                ..Default::default()
            };

            let mut private = stream(&transport);
            private.http = KalshiHttpClient::new_authenticated(&transport).unwrap();
            let (ws_client, _transport_events) = KalshiWebSocketClient::new(transport).unwrap();
            ws_client.connect().await.unwrap();
            let epoch = ws_client.connection_epoch().unwrap();
            private.ws_client = ws_client.clone();
            if settlement {
                private.config.exchange_index = 2;
                private.definitions.write().unwrap().insert(id, instrument);
                let mut state = private.state.lock().unwrap();
                state.epoch = Some(epoch);
                state.positions.insert(id, Decimal::ONE);
                state.ledger.refresh(Decimal::new(10001, 4), HashMap::new()).unwrap();
                state.barrier.lock().unwrap().prepare(id, Decimal::ZERO, settled_at, Decimal::ONE).unwrap();
            }

            let (output, mut events) = tokio::sync::mpsc::unbounded_channel();
            private.emitter.set_sender(output);
            let (_pending, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let mut recovery = Box::pin(recover_fixture(&private, &mut receiver));
            tokio::select! {
                result = &mut recovery => panic!("recovery finished before blocked collection: {result:?}"),
                () = blocked.notified() => {},
            }

            let expected = if settlement {
                let mut state = private.state.lock().unwrap();
                state.ledger.reserve(ClientOrderId::from("overlap"), Decimal::new(1, 1)).unwrap();
                "settlement signature changed".to_owned()
            } else {
                ws_client.stop().await.unwrap();
                ws_client.connect().await.unwrap();
                assert_ne!(ws_client.connection_epoch(), Some(epoch));
                "private connection changed during recovery".to_owned()
            };

            resume.notify_one();
            assert_eq!(recovery.await.unwrap_err().to_string(), expected);
            assert!(events.try_recv().is_err(), "failed recovery emitted account state");
            assert_eq!(private.state.lock().unwrap().barrier.lock().unwrap().is_blocked(), settlement);

            ws_client.stop().await.unwrap();
            http.abort();
            sockets.abort();
        }).await.unwrap();
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    #[case::covered_notice(true, false)]
    #[case::uncovered_notice(false, false)]
    #[case::report_admitted_during_pass(true, true)]
    #[tokio::test]
    async fn settlement_waits_for_rest_to_cover_notices_and_reports(
        #[case] covered: bool,
        #[case] admitted: bool,
    ) {
        use futures_util::StreamExt;

        tokio::time::timeout(Duration::from_secs(15), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let http_address = listener.local_addr().unwrap();
            let websocket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let ws_address = websocket.local_addr().unwrap();
            let mut fixtures: serde_json::Value =
                serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
            fixtures["balance"]["balance_dollars"] = "1.0001".into();
            let definitions: serde_json::Value =
                serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
            let market_json = definitions["definitions"]["settled"]["market"].clone();
            let market: crate::http::models::Market =
                serde_json::from_value(market_json.clone()).unwrap();
            let event =
                serde_json::from_value(definitions["definitions"]["settled"]["event"].clone())
                    .unwrap();
            let instrument =
                crate::http::parse::parse_instrument(&market, &event, UnixNanos::from(1))
                    .unwrap();
            let id = instrument.id;
            let mut position = fixtures["positions"]["market_positions"][0].clone();
            position["ticker"] = market.ticker.clone().into();
            position["position_fp"] = "0.00".into();
            position["exchange_index"] = 2.into();
            let settled = serde_json::json!({"market_positions": [position], "event_positions": [], "cursor": ""});
            let market_reply = serde_json::json!({"market": market_json});

            let transport = KalshiDataClientConfig {
                api_key_id: Some("settlement-test".into()),
                private_key: Some(keys::rsa_pkcs8().into()),
                base_url_http: Some(format!("http://{http_address}").into()),
                base_url_ws: Some(format!("ws://{ws_address}/ws").into()),
                ..Default::default()
            };

            let mut private = stream(&transport);
            let admission = Arc::clone(&private.state);

            let server = serve_recovery(listener, Arc::default(), move |target| {
                let path = target.split('?').next().unwrap();
                let body = match path {
                    "/account/limits" => &fixtures["limits"],
                    "/account/endpoint_costs" => &fixtures["costs"],
                    "/portfolio/balance" => &fixtures["balance"],
                    "/historical/cutoff" => &fixtures["cutoff"],
                    "/portfolio/orders" | "/historical/orders" => &fixtures["empty_orders"],
                    "/portfolio/fills" | "/historical/fills" => {
                        // A report query admits evidence after the pass began its REST reads
                        admission.lock().unwrap().reports_admitted |= admitted;
                        &fixtures["empty_fills"]
                    }
                    "/portfolio/positions" if target.contains("settlement_status=settled") => {
                        &settled
                    }
                    "/portfolio/positions" | "/historical/positions" => {
                        &fixtures["empty_positions"]
                    }
                    _ if path.starts_with("/markets/") => &market_reply,
                    _ => panic!("unexpected request {target}"),
                };

                (200, body.clone())
            });

            let http = tokio::spawn(server); // tokio-import-ok

            let sockets = tokio::spawn(async move { // tokio-import-ok
                loop {
                    let (socket, _) = websocket.accept().await.unwrap();
                    let mut ws_client = tokio_tungstenite::accept_async(socket).await.unwrap();
                    while ws_client.next().await.is_some() {}
                }
            });

            private.http = KalshiHttpClient::new_authenticated(&transport).unwrap();
            let (ws_client, _transport_events) = KalshiWebSocketClient::new(transport).unwrap();
            ws_client.connect().await.unwrap();
            private.ws_client = ws_client.clone();
            private.config.exchange_index = 2;
            private.definitions.write().unwrap().insert(id, instrument);

            // The cached flat exposure is stale while REST lacks the notified position
            let messages: serde_json::Value =
                serde_json::from_str(include_str!("../../test_data/websocket_messages.json"))
                    .unwrap();
            let mut notice = messages["position_notice"].clone();
            notice["msg"]["market_ticker"] = market.ticker.clone().into();
            notice["msg"]["position_fp"] = if covered { "0.00" } else { "0.75" }.into();
            notice["msg"]["volume_fp"] = "0.00".into();
            notice["msg"]["realized_pnl_dollars"] = "-0.070007".into();
            notice["msg"]["fees_paid_dollars"] = "0.040004".into();
            let notice = serde_json::from_value(notice).unwrap();

            {
                let mut state = private.state.lock().unwrap();
                state.positions.insert(id, Decimal::ZERO);
                state.notice(&notice, false, None).unwrap();
                // Reports admitted before the pass begins its REST reads fall inside its window
                state.reports_admitted = true;
            }

            let (output, _events) = tokio::sync::mpsc::unbounded_channel();
            private.emitter.set_sender(output);
            let (_pending, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let outcome = recover_fixture(&private, &mut receiver).await;
            let settles = covered && !admitted;

            {
                let state = private.state.lock().unwrap();
                assert_eq!(
                    outcome.as_ref().err().map(ToString::to_string),
                    admitted.then(|| "execution reports were admitted during recovery".to_owned())
                );
                assert_eq!(matches!(outcome, Ok(RecoveryOutcome::Complete)), settles);
                assert_eq!(state.barrier.lock().unwrap().sealed(id), settles);
                assert_eq!(state.notices_positions.contains_key(&id), !settles);
            }

            ws_client.stop().await.unwrap();
            http.abort();
            sockets.abort();
        })
        .await
        .unwrap();
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[tokio::test]
    async fn released_closes_do_not_repeat_metadata_reads_or_lose_late_fill_protection() {
        use std::sync::atomic::AtomicUsize;

        use nautilus_common::cache::Cache;
        use nautilus_model::{data::InstrumentClose, enums::InstrumentCloseType, types::Price};

        tokio::time::timeout(Duration::from_secs(5), async {
            let definitions: serde_json::Value =
                serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
            let mut market = definitions["definitions"]["settled"]["market"].clone();
            market["status"] = "finalized".into();
            let ticker = market["ticker"].as_str().unwrap();
            let id = crate::common::parse::parse_instrument_id(ticker).unwrap();
            let ts_event = timestamp(&Field::Value(
                market["settlement_ts"].as_str().unwrap().parse().unwrap(),
            ))
            .unwrap();

            let close = InstrumentClose::new(
                id,
                Price::from("1.000000"),
                InstrumentCloseType::ContractExpired,
                ts_event,
                ts_event,
            );

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

            let transport = KalshiDataClientConfig {
                base_url_http: Some(format!("http://{}", listener.local_addr().unwrap()).into()),
                ..Default::default()
            };

            let requests = Arc::new(Mutex::new(Vec::new()));
            let reads = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&reads);
            let server = serve_recovery(listener, requests, move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
                (200, serde_json::json!({"market":market}))
            });

            let server = tokio::spawn(server); // tokio-import-ok

            let mut stream = stream(&transport);
            stream.config.exchange_index = 2;
            let barrier = Arc::clone(&stream.state.lock().unwrap().barrier);
            stream
                .state
                .lock()
                .unwrap()
                .positions
                .insert(id, Decimal::ZERO);
            let mut cache = Cache::default();
            cache.add_instrument_close(close).unwrap();
            barrier.lock().unwrap().track(id);
            barrier
                .lock()
                .unwrap()
                .observe(&cache, stream.emitter.account_id());
            let fixtures: serde_json::Value =
                serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();

            let snapshot = KalshiExecutionSnapshot {
                orders: Vec::new(),
                fills: Vec::new(),
                positions: Vec::new(),
                positions_settled: Vec::new(),
                cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
                lookback_start: None,
                ts_init: UnixNanos::from(u64::MAX - 1000),
            };

            let mut batches = Vec::new();

            for _ in 0..3 {
                barrier.lock().unwrap().invalidate("next session");
                batches.push(stream.prepare_settlements(&snapshot).await.unwrap());
            }

            server.abort();
            assert_eq!(reads.load(Ordering::SeqCst), 0);
            assert!(batches.iter().all(Vec::is_empty));
            assert!(barrier.lock().unwrap().sealed(id));
            assert_eq!(
                barrier
                    .lock()
                    .unwrap()
                    .check_signature(id, Decimal::ZERO, ts_event)
                    .unwrap_err()
                    .to_string(),
                "settlement signature changed"
            );
            assert!(barrier.lock().unwrap().is_blocked());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn explicit_fill_notice_does_not_rewind_recovery_to_older_orders() {
        use nautilus_model::{
            enums::OrderType,
            orders::builder::OrderTestBuilder,
            types::{Price, Quantity},
        };

        use crate::http::{
            models::{Event, Market},
            parse::parse_instrument,
        };

        let definitions: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let market: Market =
            serde_json::from_value(definitions["definitions"]["live"]["market"].clone()).unwrap();
        let event: Event =
            serde_json::from_value(definitions["definitions"]["live"]["event"].clone()).unwrap();
        let instrument = parse_instrument(&market, &event, UnixNanos::from(1)).unwrap();
        let id = instrument.id;
        let private = stream(&KalshiDataClientConfig::default());
        private.definitions.write().unwrap().insert(id, instrument);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(id)
            .quantity(Quantity::from("1.00"))
            .price(Price::from("0.600000"))
            .build();
        private.state.lock().unwrap().restore(order);
        let start = UnixNanos::from(1_792_800_000_000_000_000);
        private.state.lock().unwrap().start = start;

        let mut fill_notice = serde_json::from_str::<serde_json::Value>(include_str!(
            "../../test_data/websocket_messages.json"
        ))
        .unwrap()["fill"]
            .clone();
        fill_notice["msg"]["market_ticker"] = serde_json::json!(id.symbol.as_str());
        fill_notice["msg"]["ts"] = serde_json::json!(start.as_u64() / 1_000_000_000);
        let fill_notice = serde_json::from_value(fill_notice).unwrap();
        assert!(private.notice(&fill_notice, None).unwrap());

        let mut position_notice = serde_json::from_str::<serde_json::Value>(include_str!(
            "../../test_data/websocket_messages.json"
        ))
        .unwrap()["position_small"]
            .clone();
        position_notice["msg"]["market_ticker"] = serde_json::json!(id.symbol.as_str());
        let position_notice = serde_json::from_value(position_notice).unwrap();
        assert!(private.notice(&position_notice, None).unwrap());

        let (_sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        private
            .scope_position_notices(&mut receiver, &mut RecoveryNotices::default())
            .await
            .unwrap();

        assert_eq!(private.state.lock().unwrap().start, start);
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    #[case(2, false, false)]
    #[case(3, false, true)]
    #[case(3, true, true)]
    #[tokio::test]
    async fn position_notification_scope_uses_confirmed_market_shard(
        #[case] shard: i32,
        #[case] owned: bool,
        #[case] retained: bool,
    ) {
        use nautilus_model::{
            enums::OrderType,
            orders::builder::OrderTestBuilder,
            types::{Price, Quantity},
        };
        let definitions: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut market = definitions["definitions"]["live"]["market"].clone();
        market["exchange_index"] = shard.into();
        let ticker = market["ticker"].as_str().unwrap().to_string();
        let id = crate::common::parse::parse_instrument_id(&ticker).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

        let transport = KalshiDataClientConfig {
            base_url_http: Some(format!("http://{}", listener.local_addr().unwrap()).into()),
            ..Default::default()
        };

        let requests = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&requests);

        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();

        let server = serve_recovery(listener, observed, move |target| {
            let body = if target.starts_with("/markets/") {
                serde_json::json!({"market":market})
            } else if target.starts_with("/account/limits") {
                fixtures["limits"].clone()
            } else if target.starts_with("/account/endpoint_costs") {
                fixtures["costs"].clone()
            } else if target.starts_with("/historical/cutoff") {
                fixtures["cutoff"].clone()
            } else if target.contains("/orders?") {
                fixtures["empty_orders"].clone()
            } else if target.contains("/fills?") {
                fixtures["empty_fills"].clone()
            } else if target.contains("/positions?") {
                fixtures["empty_positions"].clone()
            } else {
                panic!("unexpected request {target}")
            };

            (200, body)
        });

        let server = tokio::spawn(server); // tokio-import-ok

        let mut stream = stream(&transport);
        stream.config.exchange_index = 3;
        let start = UnixNanos::from(1_792_800_000_000_000_000);

        if owned {
            let order = OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(id)
                .quantity(Quantity::from("1.00"))
                .price(Price::from("0.600000"))
                .build();
            stream.state.lock().unwrap().restore(order);
        }

        stream.state.lock().unwrap().start = start;

        let mut notice = serde_json::from_str::<serde_json::Value>(include_str!(
            "../../test_data/websocket_messages.json"
        ))
        .unwrap()["position_refreshed"]
            .clone();
        notice["msg"]["market_ticker"] = serde_json::json!(ticker);
        let notice = serde_json::from_value(notice).unwrap();

        assert!(stream.notice(&notice, None).unwrap());
        assert_eq!(
            stream.state.lock().unwrap().start,
            start,
            "unscoped position notice must not rewind history"
        );
        let (_sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        stream
            .scope_position_notices(&mut receiver, &mut RecoveryNotices::default())
            .await
            .unwrap();
        assert_eq!(
            stream.state.lock().unwrap().start,
            if owned { UnixNanos::from(0) } else { start }
        );

        if !retained {
            let private = KalshiDataClientConfig {
                api_key_id: Some("scoped-test-key".into()),
                private_key: Some(keys::rsa_pkcs8().into()),
                ..transport.clone()
            };

            stream.http = KalshiHttpClient::new_authenticated(&private).unwrap();
            let recovery_start = stream.state.lock().unwrap().start;
            let snapshot = collect_recovery_snapshot(
                &stream.http,
                &stream.config.account_query(),
                recovery_start,
                &[],
                &[],
                None,
                &stream.state,
            )
            .await
            .unwrap();
            assert_eq!(snapshot.lookback_start, Some(start));
            assert!(snapshot.orders.is_empty());
            assert!(snapshot.fills.is_empty());
        }

        server.abort();
        assert_eq!(
            stream.state.lock().unwrap().recovery_targets(),
            if retained { vec![id] } else { Vec::new() }
        );
        assert!(!stream.ready.load(Ordering::Acquire));
        let requests = requests.lock().unwrap();
        assert_eq!(requests[0], format!("/markets/{ticker}"));

        if retained {
            assert_eq!(requests.len(), 1);
        } else {
            let reads: Vec<_> = requests
                .iter()
                .filter(|target| {
                    (target.contains("/orders?") || target.contains("/fills?"))
                        && !target.contains("status=resting")
                })
                .collect();

            assert_eq!(reads.len(), 4);
            let min_ts = format!("min_ts={}", start.as_u64() / 1_000_000_000 - 1);
            assert!(reads.iter().all(|target| target.contains(&min_ts)));
            assert_eq!(requests.len(), 10);
        }
    }
}
