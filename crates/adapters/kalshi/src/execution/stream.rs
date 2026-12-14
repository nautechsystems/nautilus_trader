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
    collections::{HashMap, HashSet},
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
        FillOwnership, IncompleteFillCoverage, MissingFillDelta, OrderPlan, PrivateState,
        RecoveryContextError, RecoveryNotices, Settlement,
    },
    load_definition, reports, timestamp,
};
use crate::{
    common::enums::MarketStatus,
    config::KalshiExecutionClientConfig,
    http::{
        client::KalshiHttpClient,
        error::KalshiHttpError,
        models::{Field, Fill, OrderStatus as VenueStatus},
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

impl PrivateStream {
    pub(super) async fn run(
        self,
        mut receiver: tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
        mut requests: tokio::sync::mpsc::UnboundedReceiver<PrivateStreamCommand>,
        cancellation: CancellationToken,
        startup: tokio::sync::oneshot::Sender<anyhow::Result<()>>,
    ) {
        let mut startup = Some(startup);

        let mut interval = time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

        loop {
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
                result = self.recover(&mut receiver) => result,
            };

            match result {
                Ok(RecoveryOutcome::Complete) => {
                    if let Some(startup) = startup.take() {
                        let _ = startup.send(Ok(()));
                    }
                }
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

        if let Err(e) = self.ws_client.stop().await {
            log::warn!("Kalshi private shutdown failed: {e}");
        }
    }

    async fn recover(
        &self,
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
    ) -> anyhow::Result<RecoveryOutcome> {
        let epoch = self
            .ws_client
            .connection_epoch()
            .context("private transport is not active")?;
        self.scope_position_notices().await?;

        let query = self.config.account_query();

        let mut notices = RecoveryNotices::default();
        let CollectedRecovery {
            balance,
            ts_event,
            cash_changed,
            snapshot,
            displaced_fills,
            started_at,
            notices_cutoff,
        } = self.collect(receiver, &query, &mut notices).await?;

        self.state
            .lock()
            .expect("private state lock is not poisoned")
            .fence_startup_cash(&snapshot.fills, self.emitter.account_id())?;

        let prepared = async {
            let settlements = self.prepare_settlements(&snapshot).await?;
            self.load_definitions(&snapshot, &settlements).await?;
            self.check_preparation(receiver, &mut notices)?;
            Ok::<_, anyhow::Error>(settlements)
        }
        .await;

        let settlements = match prepared {
            Ok(settlements) => settlements,
            Err(e) => {
                self.confirm_orders_after_failed_preparation(
                    &snapshot,
                    epoch,
                    receiver,
                    &mut notices,
                );
                return retry_if_active(Err(e), cash_changed || notices.received());
            }
        };

        anyhow::ensure!(
            self.ws_client.connection_epoch() == Some(epoch),
            "private connection changed during recovery"
        );
        let mut state = self
            .state
            .lock()
            .expect("private state lock is not poisoned");
        // REST reads can predate admitted reports; settling or advancing past them is unsafe
        anyhow::ensure!(
            !state.reports_admitted,
            "execution reports were admitted during recovery"
        );

        let PreparedOrders {
            plans,
            mut holds,
            fill_gaps,
            unresolved_quantities,
            incomplete_markets,
        } = match self.prepare_orders(&state, &snapshot, &displaced_fills, started_at) {
            Ok(orders) => orders,
            Err(e) => {
                drop(state);
                self.confirm_orders_after_failed_preparation(
                    &snapshot,
                    epoch,
                    receiver,
                    &mut notices,
                );
                return retry_if_active(Err(e), cash_changed || notices.received());
            }
        };
        state.check_startup_cash(ts_event.as_seconds(), &plans)?;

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

        // REST can lack notices received after its reads began; those wait for the next pass
        let account_id = self.emitter.account_id();
        let (coverage, pending) =
            match state.check_recovery_notices(&snapshot, &plans, &notices, u64::MAX, account_id) {
                Ok(()) => (Ok(u64::MAX), None),
                Err(e) => (
                    state
                        .check_recovery_notices(
                            &snapshot,
                            &plans,
                            &notices,
                            notices_cutoff,
                            account_id,
                        )
                        .map(|()| notices_cutoff),
                    Some(e.context("REST lacks notices received after its reads began")),
                ),
            };
        holds.extend(pending_holds(&state, &snapshot)?);

        let missing = state.missing_fill_bounds(
            &snapshot.orders,
            &plans,
            unresolved_quantities,
            account_id,
        )?;
        let mut deferred_positions = HashSet::new();
        let openings = retry_if_active(
            state.openings(
                &plans,
                &snapshot.positions,
                &settlements,
                &missing,
                &fill_gaps,
                &mut deferred_positions,
            ),
            cash_changed || notices.received(),
        )?;
        let coverage = coverage.and_then(|covered| {
            anyhow::ensure!(
                incomplete_markets.is_empty() && deferred_positions.is_empty(),
                IncompleteFillCoverage
            );
            Ok(covered)
        });
        let mut settlements = settlements;
        settlements.retain(|settlement| {
            let id = settlement.instrument_id;
            if incomplete_markets.contains(&id)
                || deferred_positions.contains(&id)
                || missing.contains_key(&id)
            {
                deferred_positions.insert(id);
                return false;
            }
            true
        });
        let amendments = state.check_amendments(&plans);
        let mapped = plans.iter().all(|plan| plan.mapped);
        state.check_settlements(&plans, &settlements)?;
        let projected = state.preview(&plans, &openings, &settlements)?;
        let positions = self.prepare_positions(&snapshot, &projected, &deferred_positions)?;

        let exposure_changed =
            projected != state.positions || external_leaves != state.external_leaves;

        if exposure_changed || plans.iter().any(OrderPlan::has_events) || coverage.is_err() {
            self.ready.store(false, Ordering::Release);
            state.invalidate();
        }

        state.ledger.refresh(balance, holds)?;
        state.record_execution(&plans);
        state.positions = openings;
        state.apply_plans(plans, &self.emitter)?;
        if mapped && let Ok(covered) = coverage {
            state.clear_notices(covered);
        }

        for Settlement {
            instrument_id: id,
            value,
            ts_event: ts_settled,
            ..
        } in settlements
        {
            // Settlement seals the market's exposure, so it waits until REST covers its notices
            if state.has_market_notice(id) {
                continue;
            }

            let definition = self
                .instrument_definition(&id)
                .context("settlement instrument definition missing")?;
            state.settle(
                &definition,
                value,
                ts_settled,
                snapshot.ts_init,
                &self.emitter,
            )?;
        }

        for position in positions {
            state.apply_position(position, &self.emitter)?;
        }

        state.external_leaves = external_leaves;
        if let Err(e) = coverage {
            state.publish_balance(&self.emitter, ts_event)?;
            return Ok(RecoveryOutcome::Incomplete(e));
        }

        if mapped {
            state.advance_recovery(started_at);
        }

        if let Some(e) = pending {
            state.publish_balance(&self.emitter, ts_event)?;
            return Ok(RecoveryOutcome::Incomplete(e));
        }

        state.epoch = Some(epoch);
        state.publish_balance(&self.emitter, ts_event)?;

        if let Err(e) = &amendments {
            log::debug!("Kalshi command admission remains blocked: {e}");
        }

        state.batches_blocking_admission.clear();
        self.ready.store(amendments.is_ok(), Ordering::Release);
        Ok(RecoveryOutcome::Complete)
    }

    fn prepare_positions(
        &self,
        snapshot: &KalshiExecutionSnapshot,
        projected: &HashMap<InstrumentId, Decimal>,
        deferred: &HashSet<InstrumentId>,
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

            if deferred.contains(&id) {
                continue;
            }
            anyhow::ensure!(
                projected.get(&id) == Some(&report.signed_decimal_qty),
                "private position does not yet cover fills"
            );
            positions.push(report);
        }

        for (id, net) in projected {
            anyhow::ensure!(
                net.is_zero()
                    || deferred.contains(id)
                    || positions.iter().any(|report| report.instrument_id == *id),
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
        let _ = self.check_preparation(receiver, notices);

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

    async fn scope_position_notices(&self) -> anyhow::Result<()> {
        let pending: Vec<_> = self
            .state
            .lock()
            .expect("private state lock is not poisoned")
            .notices_positions
            .keys()
            .copied()
            .collect();

        for id in pending {
            if !self
                .definitions
                .read()
                .expect("instrument definitions lock is not poisoned")
                .contains_key(&id)
            {
                let market = crate::providers::KalshiInstrumentProvider::load_market(
                    &self.http,
                    id.symbol.as_str(),
                )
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

            let mut state = self
                .state
                .lock()
                .expect("private state lock is not poisoned");

            // Explicit fills supersede cumulative volume, which includes pre-recovery trades
            if state.has_fill_notice(id) {
                continue;
            }

            state.start = state
                .orders
                .values()
                .filter(|context| context.order.instrument_id() == id)
                .fold(state.start, |start, context| {
                    start.min(context.order.ts_init())
                });
        }

        Ok(())
    }

    fn notice(
        &self,
        message: &KalshiWsMessage,
        recovery: Option<&mut RecoveryNotices>,
    ) -> anyhow::Result<bool> {
        if !relevant(message, &self.config.account_query()) {
            return Ok(false);
        }

        let mut state = self
            .state
            .lock()
            .expect("private state lock is not poisoned");

        // Serialize notice invalidation with startup account observation
        self.ready.store(false, Ordering::Release);
        state.notice(message, recovery.is_some())?;
        if let Some(notices) = recovery {
            notices.record(message)?;
        }

        Ok(true)
    }

    fn check_preparation(
        &self,
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
        notices: &mut RecoveryNotices,
    ) -> anyhow::Result<()> {
        let mut coverage = Ok(());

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
        state.invalidate();
    }

    async fn collect(
        &self,
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
        query: &AccountQuery,
        notices: &mut RecoveryNotices,
    ) -> anyhow::Result<CollectedRecovery> {
        let http = self.http.clone();
        let collection = async {
            let before = http.get_account_balance(query).await?;
            let started_at = get_atomic_clock_realtime().get_time_ns();

            let (notices_cutoff, start, tracked, owned, external): (_, _, Vec<_>, Vec<_>, Vec<_>) = {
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
                        .map(|context| &context.order)
                        .chain(state.canceled_fill_targets())
                        .cloned()
                        .collect(),
                    state.external_order_notices(),
                )
            };

            let (mut snapshot, displaced_fills) = collect_recovery_snapshot(
                &http,
                query,
                start,
                &tracked,
                &owned,
                || {
                    self.state
                        .lock()
                        .expect("private state lock is not poisoned")
                        .fill_notices(self.emitter.account_id())
                        .map_err(|e| KalshiHttpError::Parse(e.to_string()))
                },
                |fill| {
                    self.state
                        .lock()
                        .expect("private state lock is not poisoned")
                        .mismatched_fill(fill, self.emitter.account_id())
                        .map_err(|e| KalshiHttpError::Parse(e.to_string()))
                },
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

            Ok(CollectedRecovery {
                cash_changed: before.balance_dollars != balance.balance_dollars,
                balance: total,
                ts_event: UnixNanos::from(nanos),
                snapshot,
                displaced_fills,
                started_at,
                notices_cutoff,
            })
        };

        tokio::pin!(collection);

        loop {
            tokio::select! {
                biased;
                event = receiver.recv() => match event {
                    Some(KalshiWsEvent::Error { .. } | KalshiWsEvent::Ready { .. }) | None => {
                        anyhow::bail!("private transport changed during recovery");
                    }
                    Some(KalshiWsEvent::Message { message, .. }) => {
                        self.notice(&message, Some(notices))?;
                    }
                    Some(_) => {},
                },
                result = &mut collection => return result,

            }
        }
    }

    async fn prepare_settlements(
        &self,
        snapshot: &KalshiExecutionSnapshot,
    ) -> anyhow::Result<Vec<Settlement>> {
        let mut settlement_targets: HashSet<_> = self
            .state
            .lock()
            .expect("private state lock is not poisoned")
            .positions
            .keys()
            .map(|id| id.symbol.to_string())
            .collect();
        settlement_targets.extend(
            self.state
                .lock()
                .expect("private state lock is not poisoned")
                .recovery_targets()
                .iter()
                .map(|id| id.symbol.to_string()),
        );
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
                market.ticker == position.ticker
                    && market.status == MarketStatus::Finalized
                    && matches!(market.exchange_index, Field::Value(shard) if i64::from(shard) == i64::from(self.config.exchange_index)),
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

            let mut net = None;

            if needs_opening {
                let page = self
                    .http
                    .get_all_settlements(
                        SettlementsQuery {
                            ticker: Some(position.ticker.clone()),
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
                        record.ticker == position.ticker
                            && i64::from(record.exchange_index)
                                == i64::from(self.config.exchange_index)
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
                let count = record
                    .yes_count_fp
                    .0
                    .checked_sub(record.no_count_fp.0)
                    .context("settled contract count overflow")?;
                net = Some(count);
            }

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
                market.ticker == id.symbol.as_str()
                    && market.status == MarketStatus::Finalized
                    && matches!(market.exchange_index, Field::Value(shard) if i64::from(shard) == i64::from(self.config.exchange_index))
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

                let mut definitions = self
                    .definitions
                    .write()
                    .expect("instrument definitions lock is not poisoned");

                if definitions.get(&id).is_some_and(|current| {
                    definition
                        .as_ref()
                        .map_or(true, |loaded| current.ts_init >= loaded.ts_init)
                }) {
                    continue;
                }

                let definition = definition?;
                if let Some(sender) = &self.data_sender {
                    let data = InstrumentAny::BinaryOption(definition.clone()).into();
                    sender
                        .send(DataEvent::Data(data))
                        .map_err(|_| anyhow::anyhow!("private instrument receiver closed"))?;
                }

                definitions.insert(id, definition);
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
        state: &PrivateState,
        snapshot: &KalshiExecutionSnapshot,
        displaced_fills: &[Fill],
        started_at: UnixNanos,
    ) -> anyhow::Result<PreparedOrders> {
        let mut holds = HashMap::new();
        let mut plans = Vec::new();
        let mut fill_gaps = HashMap::<_, MissingFillDelta>::new();
        let mut unresolved_quantities = HashMap::new();
        let mut incomplete_markets = HashSet::new();
        let account_id = self.emitter.account_id();
        let mut fills_by_order = HashMap::<_, Vec<_>>::new();
        let mut disputed_counts = HashMap::<_, Decimal>::new();

        // Displaced rows can still contradict the reported count of their claimed order
        let observations = snapshot
            .fills
            .iter()
            .map(|fill| (fill, true))
            .chain(displaced_fills.iter().map(|fill| (fill, false)));

        for (fill, retained) in observations {
            match state.fill_ownership(fill, account_id)? {
                FillOwnership::Eligible if retained => fills_by_order
                    .entry(fill.order_id.as_str())
                    .or_default()
                    .push(fill),
                FillOwnership::Disputed => {
                    let count = disputed_counts
                        .entry((fill.order_id.as_str(), fill.ticker.as_str()))
                        .or_default();
                    *count = (*count).max(fill.count_fp.0);
                }
                FillOwnership::Eligible | FillOwnership::Rejected => {}
            }
        }

        for source in &snapshot.orders {
            let id = crate::common::parse::parse_instrument_id(&source.ticker)?;
            let definition = self
                .instrument_definition(&id)
                .context("private definition missing")?;

            anyhow::ensure!(
                state.source_order(source)?.is_some()
                    || source.fill_count_fp.0 <= Decimal::ZERO
                    || self.instruments.contains(&id),
                "external fill instrument must be loaded before execution connects"
            );
            let context = state.recovery_order(source, &definition, &self.emitter, started_at)?;

            let Some(context) = context else {
                reports::order(
                    source,
                    &definition,
                    self.emitter.account_id(),
                    None,
                    snapshot.ts_init,
                )?;

                anyhow::ensure!(
                    source.fill_count_fp.0.is_zero()
                        && !fills_by_order.contains_key(source.order_id.as_str()),
                    RecoveryContextError::Order
                );

                if source.status != VenueStatus::Resting {
                    continue;
                }

                let side = reports::direction(source.book_side, source.outcome_side)?;
                let venue_id = VenueOrderId::new_checked(&source.order_id)?;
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

            let fills = state.recovery_fills(
                source,
                &context,
                fills_by_order
                    .get(source.order_id.as_str())
                    .map_or(&[], Vec::as_slice),
                &definition,
                account_id,
                snapshot.ts_init,
            )?;
            let venue_id = VenueOrderId::new_checked(&source.order_id)?;
            let (plan, fill_gap) = match state.plan_recovered_order(
                source,
                (&fills.reports, fills.deferred_qty),
                &definition,
                &self.emitter,
                snapshot.ts_init,
                context.clone(),
            ) {
                Ok(plan) => {
                    let gap = plan.as_ref().map_or(Decimal::ZERO, |plan| plan.fill_gap);
                    (plan, gap)
                }
                Err(e) if e.is::<IncompleteFillCoverage>() => (
                    None,
                    source.fill_count_fp.0 - context.filled_qty().as_decimal(),
                ),
                Err(e) => return Err(e),
            };

            let mut unresolved = fills.deferred_qty;

            if !context.strategy_id().is_external()
                && disputed_counts
                    .get(&(source.order_id.as_str(), source.ticker.as_str()))
                    .is_some_and(|count| *count > source.fill_count_fp.0)
            {
                // The wrong row exceeds this order's count. Its remaining size bounds a retry.
                let remaining = plan.as_ref().map_or_else(
                    || context.quantity().as_decimal() - context.filled_qty().as_decimal(),
                    OrderPlan::remaining_quantity,
                );
                unresolved = unresolved.max(remaining);
            }

            if unresolved > Decimal::ZERO {
                unresolved_quantities.insert((venue_id, id, context.order_side()), unresolved);
            }

            if fill_gap > Decimal::ZERO {
                anyhow::ensure!(!context.strategy_id().is_external(), IncompleteFillCoverage);
                fill_gaps
                    .entry(id)
                    .or_default()
                    .add(context.order_side(), fill_gap)?;
            }

            if fill_gap > Decimal::ZERO
                || source.fill_count_fp.0 < context.filled_qty().as_decimal()
                || !fills.deferred_qty.is_zero()
                || plan.as_ref().is_some_and(OrderPlan::incomplete_fills)
            {
                incomplete_markets.insert(id);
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
            fill_gaps,
            unresolved_quantities,
            incomplete_markets,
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

struct CollectedRecovery {
    balance: Decimal,
    ts_event: UnixNanos,
    cash_changed: bool,
    snapshot: KalshiExecutionSnapshot,
    displaced_fills: Vec<Fill>,
    started_at: UnixNanos,
    notices_cutoff: u64,
}

#[derive(Debug)]
struct PreparedOrders {
    plans: Vec<OrderPlan>,
    holds: HashMap<ReservationId, Decimal>,
    fill_gaps: HashMap<InstrumentId, MissingFillDelta>,
    unresolved_quantities: HashMap<(VenueOrderId, InstrumentId, OrderSide), Decimal>,
    incomplete_markets: HashSet<InstrumentId>,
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
    use nautilus_core::UUID4;
    use nautilus_core::time::get_atomic_clock_realtime;
    #[cfg(not(all(feature = "simulation", madsim)))]
    use nautilus_model::identifiers::ClientOrderId;
    use nautilus_model::{enums::AccountType, types::Currency};
    use rstest::rstest;

    use super::*;
    use crate::config::KalshiDataClientConfig;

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
                .check_preparation(&mut receiver, &mut RecoveryNotices::default())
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
                .check_notices(&snapshot, &[], &notices, u64::MAX)
                .unwrap_err()
                .to_string(),
            "REST recovery lacks a notified order",
        );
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
        let result = private.prepare_orders(
            &private.state.lock().unwrap(),
            &snapshot,
            &[],
            snapshot.ts_init,
        );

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
                .prepare_orders(
                    &private.state.lock().unwrap(),
                    &snapshot,
                    &[],
                    snapshot.ts_init
                )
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

        let PreparedOrders { plans, holds, .. } = private
            .prepare_orders(
                &private.state.lock().unwrap(),
                &snapshot,
                &[],
                snapshot.ts_init,
            )
            .unwrap();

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

        let PreparedOrders { plans, holds, .. } = private
            .prepare_orders(
                &private.state.lock().unwrap(),
                &snapshot,
                &[],
                snapshot.ts_init,
            )
            .unwrap();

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

    #[allow(
        dead_code,
        clippy::duplicate_mod,
        reason = "reuse the authentication fixtures in the library tests"
    )]
    #[cfg(not(all(feature = "simulation", madsim)))]
    mod keys {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/integration/keys.rs"
        ));
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    #[case(false, false, "2026-10-15T00:00:00Z", false)]
    #[case(true, false, "2026-10-15T00:00:00Z", false)]
    #[case(false, true, "2026-10-24T00:00:00Z", false)]
    #[case(false, true, "2026-10-24T00:00:00Z", true)]
    #[tokio::test]
    async fn bounded_recovery_resolves_old_orders_and_scopes_settlement_history(
        #[case] archived: bool,
        #[case] resting: bool,
        #[case] lookback: &str,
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
            let start = timestamp(&Field::Value(lookback.parse().unwrap())).unwrap();
            let mut source = fixtures["order"]["order"].clone();
            let mut fill = fixtures["fills"]["fills"][0].clone();
            let ticker = source["ticker"].as_str().unwrap().to_owned();
            fill["ticker"] = ticker.clone().into();
            fill["market_ticker"] = ticker.clone().into();
            fill["order_id"] = source["order_id"].clone();
            source["created_time"] = "2026-01-01T00:00:00Z".into();
            source["last_update_time"] = fill["created_time"].clone();
            source["status"] = if resting && !canceled_empty {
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

            if resting {
                let mut order = OrderTestBuilder::new(OrderType::Limit)
                    .instrument_id(id)
                    .quantity(Quantity::from("2.00"))
                    .price(Price::from("0.600000"))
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

            let peer = RecoveryResponses {
                fixtures,
                order: source,
                fill,
                position,
                archived,
                bound: resting,
            };

            let server = serve_recovery(listener, observed, move |target| peer.response(target));
            let server = tokio::spawn(server); // tokio-import-ok

            let tracked = if canceled_empty { Vec::new() } else { vec![id] };

            let (snapshot, _) = collect_recovery_snapshot(
                &http,
                &AccountQuery {
                    subaccount: 0,
                    exchange_index: 3,
                },
                start,
                &tracked,
                &owned,
                || Ok(Default::default()),
                |_| Ok(false),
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
            } else if resting {
                assert_eq!(snapshot.positions, vec![expected_position]);
                assert_eq!(snapshot.positions_settled, Vec::new());
            } else {
                assert_eq!(snapshot.positions, Vec::new());
                assert_eq!(snapshot.positions_settled, vec![expected_position]);
            }

            let requests = requests.lock().unwrap();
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
                usize::from(!resting || canceled_empty)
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
        bound: bool,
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
                "/portfolio/fills" | "/historical/fills"
                    if self.bound && (no_fills || !target.contains("ticker=")) =>
                {
                    (200, self.fixtures["empty_fills"].clone())
                }
                "/portfolio/fills" | "/historical/fills" => {
                    (200, serde_json::json!({"fills": [self.fill], "cursor":""}))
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
        listener: tokio::net::TcpListener,
        observed: Arc<Mutex<Vec<String>>>,
        reply: impl Fn(&str) -> (u16, serde_json::Value) + Send + 'static,
    ) {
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
                .unwrap();
            observed.lock().unwrap().push(target.to_owned());
            let (status, body) = reply(target);
            let body = body.to_string();
            let response = format!(
                "HTTP/1.1 {status} Response\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CorrectedFillRecovery {
        StaleOrderCount,
        ScopedOnlyConflict,
        ScopedConflict,
        StaleCountWithValidFill,
        ExtraFillNotice,
        ScopedCorrection,
        AccountedCorrection,
        QuietRetry,
        QuietMissingRow,
        QuietCombinedMissingRows,
        StartupSmallDisputedFill,
        StartupZeroCountsReadyFirst,
        StartupZeroCountsFillFirst,
        StartupZeroCountsOppositeSides,
        StartupEarlyScopedReadyFirst,
        StartupEarlyScopedFillFirst,
        StartupExtraFillNotice,
        QuietLaggingPosition,
        CoherentCountsLaggingPosition,
        EarlyScopedCorrection,
        EarlyScopedExtraExecution,
        EarlyScopedExtraNotice,
        EarlyScopedAmbiguousCount,
        EarlyScopedOversizedRow,
        EarlyScopedAfterBookedFill,
        EarlyScopedAfterBookedFillWithNewerCountTime,
        EarlyScopedAfterBookedFillWithLowerCount,
        QuantityIncrease,
        UnprovedIncrease,
        UnmappedIncrease,
        LingeringWrongRow,
        LingeringWrongRowAfterClearance,
        Submitted,
        SubmittedMissingFromLists,
        Canceled,
        MissingOpening,
        OrdinaryEqualFills,
        OrdinaryPartialCount,
        AmbiguousClient,
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    #[case::stale_order_count(CorrectedFillRecovery::StaleOrderCount)]
    #[case::scoped_only_conflict(CorrectedFillRecovery::ScopedOnlyConflict)]
    #[case::conflicting_order_scoped_fill(CorrectedFillRecovery::ScopedConflict)]
    #[case::stale_count_with_valid_fill(CorrectedFillRecovery::StaleCountWithValidFill)]
    #[case::extra_fill_notice(CorrectedFillRecovery::ExtraFillNotice)]
    #[case::order_scoped_correction(CorrectedFillRecovery::ScopedCorrection)]
    #[case::stale_count_omits_accounted_correction(CorrectedFillRecovery::AccountedCorrection)]
    #[case::quiet_retry(CorrectedFillRecovery::QuietRetry)]
    #[case::quiet_missing_row(CorrectedFillRecovery::QuietMissingRow)]
    #[case::quiet_combined_missing_rows(CorrectedFillRecovery::QuietCombinedMissingRows)]
    #[case::startup_small_disputed_fill(CorrectedFillRecovery::StartupSmallDisputedFill)]
    #[case::startup_zero_counts_ready_first(CorrectedFillRecovery::StartupZeroCountsReadyFirst)]
    #[case::startup_zero_counts_fill_first(CorrectedFillRecovery::StartupZeroCountsFillFirst)]
    #[case::startup_zero_counts_opposite_sides(
        CorrectedFillRecovery::StartupZeroCountsOppositeSides
    )]
    #[case::startup_early_scoped_ready_first(CorrectedFillRecovery::StartupEarlyScopedReadyFirst)]
    #[case::startup_early_scoped_fill_first(CorrectedFillRecovery::StartupEarlyScopedFillFirst)]
    #[case::startup_extra_fill_notice(CorrectedFillRecovery::StartupExtraFillNotice)]
    #[case::quiet_lagging_position(CorrectedFillRecovery::QuietLaggingPosition)]
    #[case::coherent_counts_lagging_position(CorrectedFillRecovery::CoherentCountsLaggingPosition)]
    #[case::early_scoped_correction(CorrectedFillRecovery::EarlyScopedCorrection)]
    #[case::early_scoped_extra_execution(CorrectedFillRecovery::EarlyScopedExtraExecution)]
    #[case::early_scoped_extra_notice(CorrectedFillRecovery::EarlyScopedExtraNotice)]
    #[case::early_scoped_ambiguous_count(CorrectedFillRecovery::EarlyScopedAmbiguousCount)]
    #[case::early_scoped_oversized_row(CorrectedFillRecovery::EarlyScopedOversizedRow)]
    #[case::early_scoped_after_booked_fill(CorrectedFillRecovery::EarlyScopedAfterBookedFill)]
    #[case::early_scoped_after_booked_fill_with_newer_count_time(
        CorrectedFillRecovery::EarlyScopedAfterBookedFillWithNewerCountTime
    )]
    #[case::early_scoped_after_booked_fill_with_lower_count(
        CorrectedFillRecovery::EarlyScopedAfterBookedFillWithLowerCount
    )]
    #[case::quantity_increase(CorrectedFillRecovery::QuantityIncrease)]
    #[case::unproved_increase(CorrectedFillRecovery::UnprovedIncrease)]
    #[case::unmapped_increase(CorrectedFillRecovery::UnmappedIncrease)]
    #[case::lingering_wrong_row(CorrectedFillRecovery::LingeringWrongRow)]
    #[case::lingering_wrong_row_after_clearance(
        CorrectedFillRecovery::LingeringWrongRowAfterClearance
    )]
    #[case::submitted(CorrectedFillRecovery::Submitted)]
    #[case::submitted_missing_from_lists(CorrectedFillRecovery::SubmittedMissingFromLists)]
    #[case::canceled(CorrectedFillRecovery::Canceled)]
    #[case::missing_opening(CorrectedFillRecovery::MissingOpening)]
    #[case::ordinary_equal_fills(CorrectedFillRecovery::OrdinaryEqualFills)]
    #[case::ordinary_partial_count(CorrectedFillRecovery::OrdinaryPartialCount)]
    #[case::ambiguous_client(CorrectedFillRecovery::AmbiguousClient)]
    #[tokio::test]
    async fn private_recovery_delivers_corrected_fill(#[case] case: CorrectedFillRecovery) {
        use std::{
            cell::Cell,
            sync::{OnceLock, atomic::AtomicUsize},
        };

        use futures_util::StreamExt;
        use nautilus_common::messages::{ExecutionEvent, ExecutionReport, execution::ModifyOrder};
        use nautilus_model::{
            enums::{OrderSide, OrderStatus, OrderType},
            events::{
                OrderAccepted, OrderCanceled, OrderEventAny, OrderFilled, OrderPendingUpdate,
                OrderSubmitted,
            },
            identifiers::TradeId,
            orders::builder::OrderTestBuilder,
            types::{Price, Quantity},
        };
        use nautilus_network::dst::time::Instant;
        use serde_json::{Value, json};

        use self::CorrectedFillRecovery::*;
        use crate::{
            execution::{
                context::StartupCash,
                mutation::{Command, Mutation, PendingMutation},
            },
            http::{models::FixedPoint, parse::parse_instrument},
        };

        let terms_unavailable = matches!(case, UnprovedIncrease | UnmappedIncrease);
        let increase = matches!(case, QuantityIncrease | UnprovedIncrease | UnmappedIncrease);
        let earlier_fill = matches!(case, StaleOrderCount | ScopedOnlyConflict);
        let opposite_sides = case == StartupZeroCountsOppositeSides;
        let ready_first = matches!(
            case,
            StartupZeroCountsReadyFirst | StartupEarlyScopedReadyFirst
        );
        let fill_first = matches!(
            case,
            StartupZeroCountsFillFirst | StartupEarlyScopedFillFirst
        );
        let startup_early_scoped = matches!(
            case,
            StartupEarlyScopedReadyFirst | StartupEarlyScopedFillFirst
        );
        let zero_startup_counts = opposite_sides || ready_first || fill_first;
        let small_startup_fill = case == StartupSmallDisputedFill || zero_startup_counts;
        let startup_recovery = small_startup_fill || case == StartupExtraFillNotice;
        let extra_scoped = matches!(
            case,
            EarlyScopedExtraExecution
                | EarlyScopedExtraNotice
                | EarlyScopedAmbiguousCount
                | EarlyScopedOversizedRow
        );
        let early_scoped_retry = case == EarlyScopedCorrection || extra_scoped;
        let ambiguous_count = case == EarlyScopedAmbiguousCount;
        let oversized_row = case == EarlyScopedOversizedRow;
        let lower_count = case == EarlyScopedAfterBookedFillWithLowerCount;
        let scoped_after_booking = matches!(
            case,
            EarlyScopedAfterBookedFill
                | EarlyScopedAfterBookedFillWithNewerCountTime
                | EarlyScopedAfterBookedFillWithLowerCount
        );
        let lagging_position = matches!(case, QuietLaggingPosition | CoherentCountsLaggingPosition);
        let submitted = matches!(case, Submitted | SubmittedMissingFromLists);
        let quiet_retry = matches!(
            case,
            QuietRetry | QuietMissingRow | QuietCombinedMissingRows
        ) || lagging_position;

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
        let next_fill = jiff::Timestamp::from_second(now - 1).unwrap();
        let corrected_at = timestamp(&Field::Value(corrected_fill)).unwrap();
        let distinct_fill =
            jiff::Timestamp::from_millisecond(first_fill.as_millisecond() + 500).unwrap();

        let order_row = |client: &str, order: &str, filled: &str, remaining: &str, time| {
            let mut row = fixtures["order"]["order"].clone();
            row["ticker"] = ticker.into();
            row["client_order_id"] = client.into();
            row["order_id"] = order.into();
            let sell = opposite_sides && order == "order-b";
            row["book_side"] = if sell { "ask" } else { "bid" }.into();
            row["outcome_side"] = if sell { "no" } else { "yes" }.into();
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
            row["trade_id"] = trade.into();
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
        let corrected_qty = if ambiguous_count { "0.25" } else { "0.75" };
        let corrected = fill_row("noticed-fill", "order-a", corrected_qty, corrected_fill);
        let extra_qty = if oversized_row { "1.00" } else { "0.25" };
        let scoped_extra = fill_row("scoped-extra", "order-a", extra_qty, next_fill);
        let a_scoped_caught_up = if ambiguous_count {
            order_row("client-a", "order-a", "0.50", "1.50", next_fill)
        } else if oversized_row {
            order_row("client-a", "order-a", "1.75", "0.25", next_fill)
        } else {
            order_row("client-a", "order-a", "1.00", "1.00", next_fill)
        };
        let a_ambiguous_count = order_row("client-a", "order-a", "0.25", "1.75", next_fill);
        let a_oversized = order_row("client-a", "order-a", "0.75", "1.25", next_fill);
        let mismatched = fill_row("noticed-fill", "order-b", corrected_qty, corrected_fill);
        let other = fill_row("other-fill", "order-b", "0.25", corrected_fill);
        let earlier_other = fill_row("other-fill", "order-b", "0.25", first_fill);
        let equal_noticed = fill_row("noticed-fill", "order-a", "0.50", first_fill);
        let equal_other = fill_row("other-fill", "order-b", "0.50", corrected_fill);
        let a_empty = order_row("client-a", "order-a", "0.00", "2.00", accepted);
        let a_first = order_row("client-a", "order-a", "0.25", "1.75", first_fill);
        let a_equal = order_row("client-a", "order-a", "0.50", "1.50", first_fill);
        let a_corrected = order_row("client-a", "order-a", "1.00", "1.00", corrected_fill);
        let a_only_corrected = order_row("client-a", "order-a", "0.75", "1.25", corrected_fill);
        let b_empty = order_row("client-b", "order-b", "0.00", "2.00", corrected_fill);
        let b_stale = order_row("client-b", "order-b", "0.75", "1.25", corrected_fill);
        let b_stale_with_fill = order_row("client-b", "order-b", "1.00", "1.00", corrected_fill);
        let b_filled = order_row("client-b", "order-b", "0.25", "1.75", corrected_fill);
        let b_filled_again = order_row("client-b", "order-b", "0.50", "1.50", next_fill);
        let (startup_f, startup_g, startup_net) = if opposite_sides {
            ("0.25", "1.25", "-1.00")
        } else if startup_early_scoped {
            ("0.75", "0.25", "1.00")
        } else if small_startup_fill {
            ("0.25", "0.75", "1.00")
        } else {
            ("0.75", "0.25", "1.25")
        };
        let startup_wrong = fill_row("noticed-fill", "order-b", startup_f, corrected_fill);
        let startup_corrected = fill_row("noticed-fill", "order-a", startup_f, corrected_fill);
        let mut startup_other = fill_row("other-fill", "order-b", startup_g, first_fill);
        if opposite_sides {
            startup_other["book_side"] = "ask".into();
            startup_other["outcome_side"] = "no".into();
        }
        let startup_a = if startup_early_scoped {
            a_only_corrected.clone()
        } else if small_startup_fill {
            order_row("client-a", "order-a", "0.25", "1.75", corrected_fill)
        } else {
            a_corrected.clone()
        };
        let startup_b = if opposite_sides {
            order_row("client-b", "order-b", "1.25", "0.75", corrected_fill)
        } else if small_startup_fill && !startup_early_scoped {
            b_stale.clone()
        } else {
            b_filled.clone()
        };
        let booked = fill_row("unrelated-fill", "order-a", "0.50", first_fill);
        let early_scoped = fill_row("noticed-fill", "order-a", "0.25", corrected_fill);
        let early_wrong = fill_row("noticed-fill", "order-b", "0.25", corrected_fill);
        let early_other = fill_row("other-fill", "order-b", "0.25", distinct_fill);
        let a_stale_after_booking = order_row(
            "client-a",
            "order-a",
            if lower_count { "0.25" } else { "0.50" },
            if lower_count { "1.75" } else { "1.50" },
            if lower_count || case == EarlyScopedAfterBookedFillWithNewerCountTime {
                corrected_fill
            } else {
                first_fill
            },
        );
        let a_caught_up = order_row("client-a", "order-a", "0.75", "1.25", corrected_fill);
        let b_early = order_row("client-b", "order-b", "0.25", "1.75", distinct_fill);
        let user_order = |mut row: Value, updated: jiff::Timestamp| {
            row["last_updated_ts_ms"] = updated.as_millisecond().into();
            KalshiWsEvent::Message {
                generation: 0,
                message: serde_json::from_value(json!({
                    "type": "user_order", "sid": 1, "msg": row,
                }))
                .unwrap(),
            }
        };
        let b_update = user_order(b_filled.clone(), corrected_fill);
        let b_next_update = user_order(b_filled_again.clone(), next_fill);
        let increased_fill = fill_row("other-fill", "order-b", "1.00", corrected_fill);
        let next = fill_row("next-fill", "order-b", "0.25", next_fill);
        let b_old = order_row("client-b", "order-b", "0.75", "0.25", corrected_fill);
        let mut b_increasing = order_row("client-b", "order-b", "1.75", "0.25", corrected_fill);
        if case == UnmappedIncrease {
            b_increasing["status"] = "unmapped".into();
        }
        let b_increased = order_row("client-b", "order-b", "1.00", "1.00", next_fill);
        let b_next = order_row("client-b", "order-b", "1.25", "0.75", next_fill);
        let mut a_canceled = order_row("client-a", "order-a", "0.00", "0.00", next_fill);
        a_canceled["status"] = "canceled".into();
        let mut a_late = order_row("client-a", "order-a", "0.75", "0.00", next_fill);
        a_late["status"] = "executed".into();
        let ambiguous = order_row("client-a", "order-c", "0.00", "2.00", accepted);
        let mut position = fixtures["positions"]["market_positions"][0].clone();
        position["ticker"] = ticker.into();
        position["realized_pnl_dollars"] = "0.0000".into();
        position["fees_paid_dollars"] = "0.0000".into();
        position["last_updated_ts"] = json!(corrected_fill);
        let mut balance = fixtures["balance"].clone();
        balance["balance_dollars"] = "100.0000".into();

        if startup_recovery {
            balance["updated_ts"] = now.into();
        }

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
        let balance_reads = Arc::new(AtomicUsize::new(0));
        let balances = Arc::clone(&balance_reads);
        let startup_passes = Arc::new(AtomicUsize::new(0));
        let startup_cutoffs = Arc::clone(&startup_passes);
        let startup_state =
            Arc::new(OnceLock::<(Arc<Mutex<PrivateState>>, Arc<AtomicBool>)>::new());
        let observed_startup = Arc::clone(&startup_state);
        let server = serve_recovery(listener, Arc::clone(&requests), move |target| {
            let path = target.split('?').next().unwrap();
            let pass = if startup_recovery {
                if path == "/portfolio/balance" {
                    balances.fetch_add(1, Ordering::SeqCst);
                }

                if path == "/historical/cutoff" {
                    let pass = startup_cutoffs.fetch_add(1, Ordering::SeqCst);
                    if zero_startup_counts && matches!(pass, 1 | 2) {
                        let (state, ready) = observed_startup.get().unwrap();
                        let state = state.lock().unwrap();
                        let delivered = if startup_early_scoped && pass == 2 {
                            "0.75"
                        } else {
                            "0.00"
                        };
                        assert!(!ready.load(Ordering::Acquire));
                        assert_eq!(state.positions[&id], delivered.parse::<Decimal>().unwrap());
                        for (client, expected) in [("client-a", delivered), ("client-b", "0.00")] {
                            let order = &state.orders[&ClientOrderId::from(client)].order;
                            assert_eq!(order.filled_qty(), Quantity::from(expected));
                        }
                        assert!(state.has_market_notice(id));
                        assert_eq!(state.start, accepted_at);
                    }
                }
                startup_cutoffs.load(Ordering::SeqCst).saturating_sub(1)
            } else {
                current_pass.load(Ordering::SeqCst)
            };
            let body = match path {
                "/account/limits" => fixtures["limits"].clone(),
                "/account/endpoint_costs" => fixtures["costs"].clone(),
                "/portfolio/balance" => balance.clone(),
                "/historical/cutoff" => fixtures["cutoff"].clone(),
                "/portfolio/orders" if startup_recovery => {
                    let a = match pass {
                        1 if startup_early_scoped => &startup_a,
                        0..=1 if small_startup_fill => &a_empty,
                        0..=1 => &a_first,
                        _ => &startup_a,
                    };
                    let b = if pass < 2 && zero_startup_counts {
                        &b_empty
                    } else {
                        &startup_b
                    };
                    json!({"orders": [a, b], "cursor": ""})
                }
                "/portfolio/orders" if scoped_after_booking => {
                    let (a, b) = match pass {
                        0..=1 => (&a_equal, &b_empty),
                        2 => (&a_stale_after_booking, &b_early),
                        _ => (&a_caught_up, &b_early),
                    };
                    json!({"orders": [a, b], "cursor": ""})
                }
                "/portfolio/orders" => {
                    let quiet = matches!((pass, case), (1, QuietRetry) | (1..=2, QuietMissingRow));
                    let a = match (if quiet { 0 } else { pass }, case) {
                        (_, OrdinaryEqualFills) => &a_equal,
                        (1.., OrdinaryPartialCount) => &a_corrected,
                        (0, StaleOrderCount | ScopedOnlyConflict) => &a_first,
                        (0, Canceled) => &a_canceled,
                        (_, Canceled) => &a_late,
                        (1, SubmittedMissingFromLists) => &a_empty,
                        (1, EarlyScopedAmbiguousCount) => &a_ambiguous_count,
                        (1, EarlyScopedOversizedRow) => &a_oversized,
                        (1, _) if early_scoped_retry => &a_empty,
                        (n, _) if n >= 2 && extra_scoped => &a_scoped_caught_up,
                        (0, _) | (1, QuietCombinedMissingRows) | (_, MissingOpening) => &a_empty,
                        (_, StaleOrderCount | ScopedOnlyConflict | ExtraFillNotice) => &a_corrected,
                        (_, _) => &a_only_corrected,
                    };
                    let b = match (pass, case) {
                        (_, MissingOpening | OrdinaryPartialCount) => &b_empty,
                        (1.., _) if early_scoped_retry => &b_filled,
                        (_, OrdinaryEqualFills) => &b_filled_again,
                        (0, QuantityIncrease | UnprovedIncrease | UnmappedIncrease) => &b_old,
                        (1, QuantityIncrease | UnprovedIncrease | UnmappedIncrease) => {
                            &b_increasing
                        }
                        (2, QuantityIncrease | UnprovedIncrease | UnmappedIncrease) => &b_increased,
                        (_, QuantityIncrease | UnprovedIncrease | UnmappedIncrease) => &b_next,
                        (1..=2, QuietMissingRow) => &b_empty,
                        (0, _)
                        | (
                            1,
                            StaleOrderCount | ScopedOnlyConflict | ScopedCorrection
                            | AccountedCorrection | QuietRetry,
                        ) => &b_stale,
                        (1, LingeringWrongRow | LingeringWrongRowAfterClearance)
                        | (2..=3, AccountedCorrection) => &b_stale_with_fill,
                        (3.., LingeringWrongRowAfterClearance) => &b_filled_again,
                        (
                            _,
                            LingeringWrongRow
                            | LingeringWrongRowAfterClearance
                            | AccountedCorrection,
                        ) => &b_filled,
                        (1, StaleCountWithValidFill | ExtraFillNotice | QuietLaggingPosition) => {
                            &b_stale_with_fill
                        }
                        (1.., CoherentCountsLaggingPosition | QuietCombinedMissingRows) => {
                            &b_filled
                        }
                        (1.., ScopedConflict)
                        | (2.., StaleCountWithValidFill | ExtraFillNotice | QuietLaggingPosition) => {
                            &b_filled
                        }
                        _ => &b_empty,
                    };
                    let orders = match (pass, case) {
                        (0, Submitted | AmbiguousClient) | (_, SubmittedMissingFromLists) => {
                            vec![b]
                        }
                        (_, AmbiguousClient) => vec![a, b, &ambiguous],
                        _ => vec![a, b],
                    };
                    json!({"orders": orders, "cursor": ""})
                }
                "/portfolio/orders/order-a" if case == SubmittedMissingFromLists => {
                    json!({"order": if pass <= 1 { &a_empty } else { &a_only_corrected }})
                }
                "/portfolio/orders/order-a" if submitted || case == AmbiguousClient => {
                    return (404, json!({}));
                }
                "/historical/orders" => fixtures["empty_orders"].clone(),
                "/portfolio/fills" if case == OrdinaryPartialCount => {
                    let fills = match pass {
                        0 => Vec::new(),
                        1 => vec![&unrelated],
                        _ => vec![&unrelated, &corrected],
                    };
                    json!({"fills": fills, "cursor": ""})
                }
                "/portfolio/fills" if startup_recovery => {
                    let mut fills = Vec::new();

                    if startup_early_scoped {
                        if target.contains("order_id=order-a") && pass >= 1 {
                            fills.push(&startup_corrected);
                        } else if !target.contains("order_id=") {
                            fills.push(if pass < 2 {
                                &startup_wrong
                            } else {
                                &startup_other
                            });
                        }
                    } else if !target.contains("order_id=") {
                        if pass < 2 {
                            fills.push(&startup_wrong);
                        } else {
                            fills.extend([&startup_corrected, &startup_other]);
                        }

                        if case == StartupExtraFillNotice {
                            fills.push(&unrelated);
                        }
                    }
                    json!({"fills": fills, "cursor": ""})
                }
                "/portfolio/fills" if scoped_after_booking => {
                    let fills = if target.contains("order_id=order-a") {
                        match pass {
                            2.. => vec![&booked, &early_scoped],
                            _ => vec![&booked],
                        }
                    } else if target.contains("order_id=order-b") {
                        if pass >= 2 {
                            vec![&early_other]
                        } else {
                            Vec::new()
                        }
                    } else {
                        match pass {
                            0 => vec![&booked],
                            1 => vec![&booked, &early_wrong],
                            2 => vec![&booked, &early_other],
                            _ => vec![&booked, &early_scoped, &early_other],
                        }
                    };
                    json!({"fills": fills, "cursor": ""})
                }
                "/portfolio/fills" if target.contains("order_id=order-b") => {
                    let fills = match (pass, case) {
                        (0, ScopedConflict | ScopedOnlyConflict) => vec![&mismatched],
                        (1, ScopedConflict) => vec![&mismatched, &other],
                        (
                            1,
                            StaleCountWithValidFill
                            | LingeringWrongRow
                            | LingeringWrongRowAfterClearance,
                        )
                        | (2.., AccountedCorrection) => vec![&other],
                        (3.., LingeringWrongRowAfterClearance) => vec![&other, &next],
                        (1.., QuantityIncrease | UnprovedIncrease | UnmappedIncrease) => {
                            vec![&increased_fill]
                        }
                        _ => Vec::new(),
                    };
                    json!({"fills": fills, "cursor": ""})
                }
                "/portfolio/fills" if target.contains("order_id=order-a") => {
                    let fills = match (pass, case) {
                        (_, OrdinaryEqualFills) => vec![&equal_noticed],
                        (1.., _) if extra_scoped => vec![&corrected, &scoped_extra],
                        (0, StaleOrderCount | ScopedOnlyConflict) => vec![&unrelated],
                        (0, _)
                        | (1, QuietRetry | QuietCombinedMissingRows)
                        | (1..=2, QuietMissingRow)
                        | (1, SubmittedMissingFromLists)
                        | (_, MissingOpening) => Vec::new(),
                        (_, StaleOrderCount | ScopedOnlyConflict | ExtraFillNotice) => {
                            vec![&unrelated, &corrected]
                        }
                        (_, _) => vec![&corrected],
                    };
                    json!({"fills": fills, "cursor": ""})
                }
                "/portfolio/fills" => {
                    let fills = match (pass, case) {
                        (0..=1, OrdinaryEqualFills) => vec![&equal_noticed],
                        (_, OrdinaryEqualFills) => vec![&equal_noticed, &equal_other],
                        (0, StaleOrderCount) => vec![&unrelated, &mismatched],
                        (0, ScopedOnlyConflict) => vec![&unrelated],
                        (_, MissingOpening)
                        | (1..=2, QuietMissingRow)
                        | (1.., SubmittedMissingFromLists) => Vec::new(),
                        (0, _) | (1, QuietRetry | QuietCombinedMissingRows) => vec![&mismatched],
                        (_, QuietCombinedMissingRows) => vec![&corrected, &other],
                        (1..=2, QuantityIncrease | UnprovedIncrease | UnmappedIncrease) => {
                            vec![&corrected, &increased_fill]
                        }
                        (_, QuantityIncrease | UnprovedIncrease | UnmappedIncrease) => {
                            vec![&corrected, &increased_fill, &next]
                        }
                        (3.., LingeringWrongRowAfterClearance) => vec![&mismatched, &other, &next],
                        (_, LingeringWrongRow | LingeringWrongRowAfterClearance) => {
                            vec![&mismatched, &other]
                        }
                        (_, Submitted | Canceled | AmbiguousClient) => Vec::new(),
                        (_, QuietRetry | QuietMissingRow) => vec![&corrected],
                        (1, _) if early_scoped_retry => vec![&earlier_other],
                        (n, _) if n >= 2 && extra_scoped => vec![&earlier_other],
                        (_, EarlyScopedCorrection) => vec![&corrected, &earlier_other],
                        (_, CoherentCountsLaggingPosition) => vec![&corrected, &other],
                        (_, ScopedConflict | StaleCountWithValidFill | QuietLaggingPosition) => {
                            vec![&corrected, &other]
                        }
                        (_, ExtraFillNotice) => vec![&unrelated, &corrected, &other],
                        (_, StaleOrderCount | ScopedOnlyConflict) => vec![&unrelated, &corrected],
                        (_, ScopedCorrection) | (1, AccountedCorrection) => Vec::new(),
                        (_, AccountedCorrection) => vec![&other],
                        _ => unreachable!("fill schedule handled by a separate response"),
                    };
                    json!({"fills": fills, "cursor": ""})
                }
                "/historical/fills" => fixtures["empty_fills"].clone(),
                "/portfolio/positions" if !target.contains("settlement_status=settled") => {
                    let mut position = position.clone();
                    if early_scoped_retry {
                        position["last_updated_ts"] = json!(match pass {
                            1 if oversized_row => corrected_fill,
                            1 => first_fill,
                            2.. if extra_scoped => next_fill,
                            _ => corrected_fill,
                        });
                    }

                    position["position_fp"] = match (pass, case) {
                        (_, _) if startup_recovery => startup_net,
                        (_, OrdinaryEqualFills) => "1.00",
                        (1, OrdinaryPartialCount) => "0.25",
                        (2.., OrdinaryPartialCount) => "1.00",
                        (0, StaleOrderCount | ScopedOnlyConflict) => "0.25",
                        (2, QuietMissingRow) => "2.25",
                        (0, QuietCombinedMissingRows) => "0.75",
                        (_, QuietRetry | QuietMissingRow | MissingOpening)
                        | (0..=1, QuietLaggingPosition | CoherentCountsLaggingPosition)
                        | (_, SubmittedMissingFromLists) => "0.75",
                        (1, _) if oversized_row => "1.00",
                        (1, _) if early_scoped_retry => "0.25",
                        (n, _) if n >= 2 && oversized_row => "2.00",
                        (n, _) if n >= 2 && ambiguous_count => "0.75",
                        (n, _) if n >= 2 && extra_scoped => "1.25",
                        (0, _) => "0.00",
                        (1..=2, QuantityIncrease | UnprovedIncrease | UnmappedIncrease) => "1.75",
                        (_, QuantityIncrease | UnprovedIncrease | UnmappedIncrease) => "2.00",
                        (_, Submitted | Canceled | AmbiguousClient) => "0.75",
                        (_, ScopedCorrection) | (1, AccountedCorrection) => "0.75",
                        (3.., LingeringWrongRowAfterClearance) => "1.25",
                        (_, ExtraFillNotice) => "1.25",
                        (_, _) => "1.00",
                    }
                    .into();

                    if scoped_after_booking {
                        let (net, updated) = match pass {
                            0..=1 => ("0.50", first_fill),
                            2 => ("0.75", distinct_fill),
                            _ => ("1.00", corrected_fill),
                        };
                        position["position_fp"] = net.into();
                        position["last_updated_ts"] = json!(updated);
                    }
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
        private
            .definitions
            .write()
            .unwrap()
            .insert(id, instrument.clone());
        {
            let mut state = private.state.lock().unwrap();
            state.start = accepted_at;

            for (client, venue) in [("client-a", "order-a"), ("client-b", "order-b")] {
                let quantity = match (client, case) {
                    ("client-b", QuantityIncrease | UnprovedIncrease | UnmappedIncrease) => "1.00",
                    ("client-a", Canceled) => "0.75",
                    _ => "2.00",
                };
                let mut order = OrderTestBuilder::new(OrderType::Limit)
                    .instrument_id(id)
                    .trader_id(private.emitter.trader_id())
                    .client_order_id(client.into())
                    .side(if opposite_sides && client == "client-b" {
                        OrderSide::Sell
                    } else {
                        OrderSide::Buy
                    })
                    .quantity(Quantity::from(quantity))
                    .price(Price::from("0.6000"))
                    .ts_init(accepted_at)
                    .build();

                if client == "client-a" && (submitted || case == AmbiguousClient) {
                    order
                        .apply(OrderEventAny::Submitted(OrderSubmitted::new(
                            order.trader_id(),
                            order.strategy_id(),
                            id,
                            order.client_order_id(),
                            private.emitter.account_id(),
                            UUID4::new(),
                            accepted_at,
                            accepted_at,
                        )))
                        .unwrap();
                    state.restore(order);
                    continue;
                }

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
                    )))
                    .unwrap();

                if client == "client-a" && case == Canceled {
                    let canceled_at = timestamp(&Field::Value(next_fill)).unwrap();
                    order
                        .apply(OrderEventAny::Canceled(OrderCanceled::new(
                            order.trader_id(),
                            order.strategy_id(),
                            id,
                            order.client_order_id(),
                            UUID4::new(),
                            canceled_at,
                            canceled_at,
                            false,
                            Some(venue.into()),
                            Some(private.emitter.account_id()),
                            None,
                        )))
                        .unwrap();
                }

                if client == "client-b" && terms_unavailable {
                    let pending_at = UnixNanos::from(corrected_at.as_u64() + 1);
                    order
                        .apply(OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                            order.trader_id(),
                            order.strategy_id(),
                            id,
                            order.client_order_id(),
                            order.account_id(),
                            UUID4::new(),
                            pending_at,
                            pending_at,
                            false,
                            order.venue_order_id(),
                        )))
                        .unwrap();
                }
                state.restore(order);
            }
            state.seed_positions([]).unwrap();
        }

        let b_client = ClientOrderId::from("client-b");

        if increase {
            let command_id = UUID4::new();
            let order = {
                let mut state = private.state.lock().unwrap();
                let order = state.orders[&b_client].order.clone();
                state.mutations.insert(
                    b_client,
                    PendingMutation {
                        command_id,
                        started: order.ts_last(),
                        dispatched: true,
                        acknowledgement: None,
                        terms: Some((Quantity::from("2.00"), Price::from("0.6000"))),
                    },
                );
                order
            };
            let (refresh, _) = tokio::sync::mpsc::unbounded_channel();
            let mutation = Mutation {
                command: Command::Modify(ModifyOrder::new(
                    order.trader_id(),
                    None,
                    order.strategy_id(),
                    id,
                    b_client,
                    order.venue_order_id(),
                    Some(Quantity::from("2.00")),
                    None,
                    None,
                    command_id,
                    order.ts_last(),
                    None,
                    None,
                )),
                order,
                definition: instrument,
                shard: private.config.exchange_index,
                subaccount: private.config.subaccount,
                http: private.http.clone(),
                state: Arc::clone(&private.state),
                emitter: private.emitter.clone(),
                ready: Arc::clone(&private.ready),
                ws_client: private.ws_client.clone(),
                epoch: private.ws_client.connection_epoch().unwrap(),
                deadline: Instant::now(),
                refresh,
                cancellation: CancellationToken::new(),
            };
            mutation
                .acknowledge(
                    "order-b",
                    &Field::Missing,
                    next_fill.as_millisecond(),
                    Some(FixedPoint(Decimal::ONE)),
                )
                .unwrap();
        }

        let (output, mut events) = tokio::sync::mpsc::unbounded_channel();
        private.emitter.set_sender(output);
        let (pending, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let fill_notice = |trade, order, time: jiff::Timestamp| KalshiWsEvent::Message {
            generation: 0,
            message: serde_json::from_value(json!({
                "type": "fill",
                "sid": 0,
                "msg": {"trade_id": trade, "fill_id": trade,
                    "order_id": order, "market_ticker": ticker,
                    "exchange_index": 3, "subaccount": 0,
                    "ts_ms": time.as_millisecond() + 1},
            }))
            .unwrap(),
        };
        let notice = fill_notice("noticed-fill", "order-a", corrected_fill);

        if case == StartupExtraFillNotice {
            pending
                .send(fill_notice("unrelated-fill", "order-a", first_fill))
                .unwrap();
        }

        if extra_scoped {
            pending
                .send(fill_notice("other-fill", "order-b", first_fill))
                .unwrap();
        }

        if ready_first {
            pending
                .send(KalshiWsEvent::Ready { generation: 0 })
                .unwrap();
        }

        if !matches!(case, MissingOpening | OrdinaryPartialCount) && !scoped_after_booking {
            pending.send(notice.clone()).unwrap();
        }

        if fill_first {
            pending
                .send(KalshiWsEvent::Ready { generation: 0 })
                .unwrap();
        }

        if startup_recovery {
            private.ready.store(false, Ordering::Release);
            private.state.lock().unwrap().startup_cash = Some(StartupCash::new(accepted_at));
            let state = Arc::clone(&private.state);
            let ready = Arc::clone(&private.ready);
            assert!(
                startup_state
                    .set((Arc::clone(&state), Arc::clone(&ready)))
                    .is_ok()
            );
            let (refresh, commands) = tokio::sync::mpsc::unbounded_channel();
            let (startup, initialized) = tokio::sync::oneshot::channel();
            let cancellation = CancellationToken::new();
            let worker =
                tokio::spawn(private.run(receiver, commands, cancellation.clone(), startup)); // tokio-import-ok
            let started = tokio::time::timeout(Duration::from_secs(10), initialized)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "startup timed out after requests: {:?}",
                        requests.lock().unwrap()
                    )
                })
                .unwrap();
            let reads = startup_passes.load(Ordering::SeqCst);
            assert!(
                started.is_ok(),
                "startup failed after {reads} reads: {started:?}"
            );
            assert_eq!(reads, 3);
            assert_eq!(balance_reads.load(Ordering::SeqCst), 6);
            let mut attempt = 1;
            let fills: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
                .filter_map(|event| match event {
                    ExecutionEvent::Order(OrderEventAny::Filled(fill)) => Some((attempt, fill)),
                    ExecutionEvent::Account(_) => {
                        attempt += 1;
                        None
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(fills.len(), 2 + usize::from(case == StartupExtraFillNotice));
            let mut expected = Vec::new();
            if case == StartupExtraFillNotice {
                expected.push(("unrelated-fill", "order-a", "0.25", first_fill));
            }
            let on_a = ("noticed-fill", "order-a", startup_f, corrected_fill);
            let on_b = ("other-fill", "order-b", startup_g, first_fill);

            if startup_early_scoped {
                assert_eq!([fills[0].0, fills[1].0], [2, 3]);
                expected.extend([on_a, on_b]);
            } else {
                expected.extend([on_b, on_a]);
            }

            for ((_, fill), (trade, venue, qty, time)) in fills.iter().zip(expected) {
                assert_eq!(fill.trade_id, TradeId::from(trade));
                assert_eq!(fill.venue_order_id, VenueOrderId::from(venue));
                assert_eq!(fill.last_qty, Quantity::from(qty));
                assert_eq!(fill.last_px, Price::from("0.6000"));
                assert_eq!(fill.commission.unwrap().as_decimal(), Decimal::ZERO);
                assert_eq!(fill.ts_event, timestamp(&Field::Value(time)).unwrap());
            }
            {
                let state = state.lock().unwrap();
                assert_eq!(
                    state.positions[&id],
                    startup_net.parse::<Decimal>().unwrap()
                );
                assert!(!state.has_market_notice(id));
                assert!(ready.load(Ordering::Acquire));
            }

            refresh.send(PrivateStreamCommand::Refresh).unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match events.recv().await.unwrap() {
                        ExecutionEvent::Account(_) => break,
                        ExecutionEvent::Report(ExecutionReport::Position(_)) => {}
                        event => panic!("unexpected replay event: {event:?}"),
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(startup_passes.load(Ordering::SeqCst), 4);
            assert_eq!(balance_reads.load(Ordering::SeqCst), 8);
            assert_eq!(
                state.lock().unwrap().positions[&id],
                startup_net.parse::<Decimal>().unwrap()
            );
            assert!(ready.load(Ordering::Acquire));
            cancellation.cancel();
            worker.await.unwrap();
            return;
        }

        let position_reports = Cell::new(0);
        let mut drain_fills = || {
            position_reports.set(0);
            std::iter::from_fn(|| events.try_recv().ok())
                .filter_map(|event| match event {
                    ExecutionEvent::Order(OrderEventAny::Filled(fill)) => Some(fill),
                    ExecutionEvent::Report(ExecutionReport::Position(_)) => {
                        position_reports.set(position_reports.get() + 1);
                        None
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let first = private.recover(&mut receiver).await;
        let fills = drain_fills();

        if case == OrdinaryPartialCount {
            assert!(matches!(first, Ok(RecoveryOutcome::Complete)), "{first:?}");
            assert!(fills.is_empty());

            pass.store(1, Ordering::SeqCst);
            let partial = private.recover(&mut receiver).await;
            let fills = drain_fills();
            assert!(
                fills.is_empty(),
                "published fills before REST covered the order count: {fills:?}"
            );
            assert!(partial.unwrap_err().is::<IncompleteFillCoverage>());

            pass.store(2, Ordering::SeqCst);
            let complete = private.recover(&mut receiver).await;
            assert!(
                matches!(complete, Ok(RecoveryOutcome::Complete)),
                "{complete:?}"
            );
            let fills = drain_fills();
            assert_eq!(fills.len(), 2);
            for (fill, (trade, qty)) in fills
                .iter()
                .zip([("unrelated-fill", "0.25"), ("noticed-fill", "0.75")])
            {
                assert_eq!(fill.trade_id, TradeId::from(trade));
                assert_eq!(fill.venue_order_id, VenueOrderId::from("order-a"));
                assert_eq!(fill.last_qty, Quantity::from(qty));
            }
            assert!(matches!(
                private.recover(&mut receiver).await,
                Ok(RecoveryOutcome::Complete)
            ));
            assert!(drain_fills().is_empty());
            return;
        }

        if scoped_after_booking {
            let check_fill = |fills: Vec<OrderFilled>, trade, venue, qty, time| {
                assert_eq!(fills.len(), 1);
                assert_eq!(fills[0].trade_id, TradeId::from(trade));
                assert_eq!(fills[0].venue_order_id, VenueOrderId::from(venue));
                assert_eq!(fills[0].last_qty, Quantity::from(qty));
                assert_eq!(fills[0].ts_event, timestamp(&Field::Value(time)).unwrap());
            };
            assert!(matches!(first, Ok(RecoveryOutcome::Complete)), "{first:?}");
            check_fill(fills, "unrelated-fill", "order-a", "0.50", first_fill);

            pending
                .send(fill_notice("other-fill", "order-b", distinct_fill))
                .unwrap();
            pending.send(notice).unwrap();
            pass.store(1, Ordering::SeqCst);
            let wrong_owner = private.recover(&mut receiver).await;
            assert!(
                matches!(wrong_owner, Ok(RecoveryOutcome::Incomplete(_))),
                "{wrong_owner:?}"
            );
            assert!(drain_fills().is_empty());

            pass.store(2, Ordering::SeqCst);
            let retry = private.recover(&mut receiver).await;
            assert!(
                matches!(retry, Ok(RecoveryOutcome::Incomplete(_))),
                "{retry:?}"
            );
            check_fill(
                drain_fills(),
                "other-fill",
                "order-b",
                "0.25",
                distinct_fill,
            );
            assert!(!private.ready.load(Ordering::Acquire));
            {
                let state = private.state.lock().unwrap();
                assert_eq!(state.positions[&id], Decimal::new(75, 2));
                let (notices, _) = state.fill_notices(private.emitter.account_id()).unwrap();
                assert!(notices.contains_key(&TradeId::from("noticed-fill")));
            }

            pass.store(3, Ordering::SeqCst);
            let caught_up = private.recover(&mut receiver).await;
            assert!(
                matches!(caught_up, Ok(RecoveryOutcome::Complete)),
                "{caught_up:?}"
            );
            check_fill(
                drain_fills(),
                "noticed-fill",
                "order-a",
                "0.25",
                corrected_fill,
            );
            assert!(private.ready.load(Ordering::Acquire));
            assert_eq!(private.state.lock().unwrap().positions[&id], Decimal::ONE);
            assert!(!private.state.lock().unwrap().has_market_notice(id));
            assert!(matches!(
                private.recover(&mut receiver).await,
                Ok(RecoveryOutcome::Complete)
            ));
            assert!(drain_fills().is_empty());
            return;
        }

        if case == MissingOpening {
            assert!(first.unwrap_err().is::<RecoveryContextError>());
            assert!(fills.is_empty());
            return;
        }

        if case == OrdinaryEqualFills {
            assert!(first.unwrap_err().is::<IncompleteFillCoverage>());
            assert!(fills.is_empty());
            pass.store(1, Ordering::SeqCst);
            let quiet = private.recover(&mut receiver).await;
            assert!(quiet.unwrap_err().is::<IncompleteFillCoverage>());
            assert!(drain_fills().is_empty());
            assert_eq!(position_reports.get(), 0);
            assert!(!private.ready.load(Ordering::Acquire));
            assert!(private.state.lock().unwrap().has_market_notice(id));

            pass.store(2, Ordering::SeqCst);
            let coherent = private.recover(&mut receiver).await;
            assert!(
                matches!(coherent, Ok(RecoveryOutcome::Complete)),
                "{coherent:?}"
            );
            let fills = drain_fills();
            assert_eq!(fills.len(), 2);

            for (trade_id, venue_id) in [("noticed-fill", "order-a"), ("other-fill", "order-b")] {
                assert!(
                    fills
                        .iter()
                        .any(|fill| fill.trade_id == TradeId::from(trade_id)
                            && fill.venue_order_id == VenueOrderId::from(venue_id)
                            && fill.last_qty == Quantity::from("0.50"))
                );
            }

            assert_eq!(private.state.lock().unwrap().positions[&id], Decimal::ONE);
            assert!(!private.state.lock().unwrap().has_market_notice(id));
            assert!(private.ready.load(Ordering::Acquire));
            assert!(matches!(
                private.recover(&mut receiver).await,
                Ok(RecoveryOutcome::Complete)
            ));
            assert!(drain_fills().is_empty());
            return;
        }

        if quiet_retry {
            assert!(
                !first
                    .as_ref()
                    .is_err_and(|e| e.is::<RecoveryContextError>())
            );
        }

        if earlier_fill {
            assert_eq!(
                fills.len(),
                1,
                "expected the unrelated fill on pass 1: {first:?}"
            );
            assert_eq!(fills[0].trade_id, TradeId::from("unrelated-fill"));
            assert_eq!(fills[0].venue_order_id, VenueOrderId::from("order-a"));
            assert_eq!(fills[0].last_qty, Quantity::from("0.25"));
            assert_eq!(
                fills[0].ts_event,
                timestamp(&Field::Value(first_fill)).unwrap()
            );
            assert!(matches!(first, Ok(RecoveryOutcome::Incomplete(_))));
            assert!(!private.ready.load(Ordering::Acquire));
            let state = private.state.lock().unwrap();
            assert!(state.has_market_notice(id));
            assert_eq!(state.positions[&id], Decimal::new(25, 2));
            assert_eq!(state.start, accepted_at);
            assert!(requests.lock().unwrap().iter().any(|target| {
                target.starts_with("/portfolio/fills?") && target.contains("order_id=order-b")
            }));
        } else {
            assert!(fills.is_empty());
        }

        if submitted || case == Canceled {
            let state = private.state.lock().unwrap();
            let a = &state.orders[&ClientOrderId::from("client-a")].order;
            assert_eq!(
                a.status(),
                if submitted {
                    OrderStatus::Submitted
                } else {
                    OrderStatus::Canceled
                },
            );
            assert_eq!(a.filled_qty(), Quantity::from("0.00"));
            assert!(state.has_market_notice(id));
        }

        requests.lock().unwrap().clear();
        pass.store(1, Ordering::SeqCst);

        if case == ExtraFillNotice {
            pending
                .send(KalshiWsEvent::Message {
                    generation: 0,
                    message: serde_json::from_value(json!({
                        "type": "fill", "sid": 0,
                        "msg": {"trade_id": "unrelated-fill", "fill_id": "unrelated-fill",
                            "order_id": "order-a", "market_ticker": ticker,
                            "exchange_index": 3, "subaccount": 0,
                            "ts_ms": first_fill.as_millisecond() + 1},
                    }))
                    .unwrap(),
                })
                .unwrap();
        }

        if case == EarlyScopedExtraNotice {
            pending
                .send(fill_notice("scoped-extra", "order-a", next_fill))
                .unwrap();
        }

        let retry = private.recover(&mut receiver).await;
        let fills = drain_fills();

        if case == AmbiguousClient {
            assert!(retry.is_err() || matches!(retry, Ok(RecoveryOutcome::Incomplete(_))));
            assert!(fills.is_empty());
            assert!(!private.ready.load(Ordering::Acquire));
            let state = private.state.lock().unwrap();
            assert!(state.has_market_notice(id));
            assert_eq!(
                state.orders[&ClientOrderId::from("client-a")]
                    .order
                    .venue_order_id(),
                None
            );
            assert!(
                !requests
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|target| target.contains("order_id=order-a"))
            );
            return;
        }

        if case == QuietCombinedMissingRows {
            assert!(
                matches!(retry, Ok(RecoveryOutcome::Incomplete(_))),
                "{retry:?}"
            );
            assert!(fills.is_empty());
            assert_eq!(position_reports.get(), 0);
            assert!(!private.ready.load(Ordering::Acquire));
            assert!(private.state.lock().unwrap().has_market_notice(id));

            pass.store(2, Ordering::SeqCst);
            let recovered = private.recover(&mut receiver).await;
            assert!(
                matches!(recovered, Ok(RecoveryOutcome::Complete)),
                "{recovered:?}"
            );
            let fills = drain_fills();
            assert_eq!(fills.len(), 2);

            for (trade, venue, qty) in [
                ("noticed-fill", "order-a", "0.75"),
                ("other-fill", "order-b", "0.25"),
            ] {
                assert!(
                    fills
                        .iter()
                        .any(|fill| fill.trade_id == TradeId::from(trade)
                            && fill.venue_order_id == VenueOrderId::from(venue)
                            && fill.last_qty == Quantity::from(qty)
                            && fill.ts_event == corrected_at)
                );
            }

            assert!(private.ready.load(Ordering::Acquire));
            assert!(!private.state.lock().unwrap().has_market_notice(id));
            assert!(matches!(
                private.recover(&mut receiver).await,
                Ok(RecoveryOutcome::Complete)
            ));
            assert!(drain_fills().is_empty());
            return;
        }

        if matches!(
            case,
            QuietRetry | QuietMissingRow | SubmittedMissingFromLists
        ) {
            assert!(
                matches!(retry, Ok(RecoveryOutcome::Incomplete(_))),
                "{retry:?}"
            );
            assert!(fills.is_empty());
            assert_eq!(position_reports.get(), 0);
            assert!(!private.ready.load(Ordering::Acquire));
            {
                let state = private.state.lock().unwrap();
                assert!(state.has_market_notice(id));
                assert_eq!(state.positions[&id], Decimal::ZERO);
                assert_eq!(state.start, accepted_at);
            }
            assert!(requests.lock().unwrap().iter().any(|target| {
                target.starts_with("/portfolio/fills?") && target.contains("order_id=order-a")
            }));

            if case == SubmittedMissingFromLists {
                let state = private.state.lock().unwrap();
                assert!(
                    state.orders[&ClientOrderId::from("client-a")]
                        .order
                        .venue_order_id()
                        .is_none()
                );
                assert!(
                    requests
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|target| target.starts_with("/portfolio/orders/order-a"))
                );
            }

            if case == QuietMissingRow {
                pass.store(2, Ordering::SeqCst);
                assert!(matches!(
                    private
                        .recover(&mut receiver)
                        .await
                        .unwrap_err()
                        .downcast_ref(),
                    Some(RecoveryContextError::Position)
                ));
                assert!(drain_fills().is_empty());
                assert_eq!(position_reports.get(), 0);
                assert!(private.state.lock().unwrap().has_market_notice(id));
            }

            pass.store(
                if case == QuietMissingRow { 3 } else { 2 },
                Ordering::SeqCst,
            );
            let recovered = private.recover(&mut receiver).await;
            assert!(
                matches!(recovered, Ok(RecoveryOutcome::Complete)),
                "{recovered:?}"
            );
            let fills = drain_fills();
            assert_eq!(fills.len(), 1);
            assert_eq!(fills[0].trade_id, TradeId::from("noticed-fill"));
            assert_eq!(fills[0].venue_order_id, VenueOrderId::from("order-a"));
            assert_eq!(fills[0].last_qty, Quantity::from("0.75"));
            assert_eq!(fills[0].ts_event, corrected_at);
            assert!(private.ready.load(Ordering::Acquire));
            assert!(!private.state.lock().unwrap().has_market_notice(id));
            assert!(matches!(
                private.recover(&mut receiver).await,
                Ok(RecoveryOutcome::Complete)
            ));
            assert!(drain_fills().is_empty());
            return;
        }

        if early_scoped_retry {
            assert!(
                matches!(retry, Ok(RecoveryOutcome::Incomplete(_))),
                "{retry:?}"
            );
            assert!(!private.ready.load(Ordering::Acquire));
            assert!(private.state.lock().unwrap().has_market_notice(id));
            assert_eq!(fills.len(), 1 + usize::from(oversized_row));
            assert_eq!(fills[0].trade_id, TradeId::from("other-fill"));
            assert_eq!(fills[0].venue_order_id, VenueOrderId::from("order-b"));
            assert_eq!(fills[0].last_qty, Quantity::from("0.25"));
            assert_eq!(
                fills[0].ts_event,
                timestamp(&Field::Value(first_fill)).unwrap()
            );

            if oversized_row {
                assert_eq!(fills[1].trade_id, TradeId::from("noticed-fill"));
                assert_eq!(fills[1].venue_order_id, VenueOrderId::from("order-a"));
                assert_eq!(fills[1].last_qty, Quantity::from("0.75"));
                assert_eq!(fills[1].ts_event, corrected_at);
            }

            let retry_net = if oversized_row {
                Decimal::ONE
            } else {
                Decimal::new(25, 2)
            };
            assert_eq!(private.state.lock().unwrap().positions[&id], retry_net);
            assert_eq!(private.state.lock().unwrap().start, accepted_at);

            if case == EarlyScopedExtraExecution {
                pending
                    .send(fill_notice("scoped-extra", "order-a", next_fill))
                    .unwrap();
            }

            pass.store(2, Ordering::SeqCst);
            let recovered = private.recover(&mut receiver).await;
            assert!(
                matches!(recovered, Ok(RecoveryOutcome::Complete)),
                "{recovered:?}"
            );
            let fills = drain_fills();
            assert_eq!(fills.len(), 1 + usize::from(extra_scoped && !oversized_row));
            if !oversized_row {
                assert_eq!(fills[0].trade_id, TradeId::from("noticed-fill"));
                assert_eq!(fills[0].venue_order_id, VenueOrderId::from("order-a"));
                assert_eq!(fills[0].last_qty, Quantity::from(corrected_qty));
                assert_eq!(fills[0].ts_event, corrected_at);
            }

            if extra_scoped {
                let extra = fills.last().unwrap();
                assert_eq!(extra.trade_id, TradeId::from("scoped-extra"));
                assert_eq!(extra.venue_order_id, VenueOrderId::from("order-a"));
                assert_eq!(extra.last_qty, Quantity::from(extra_qty));
                assert_eq!(extra.ts_event, timestamp(&Field::Value(next_fill)).unwrap());
            }

            let net = if oversized_row {
                Decimal::TWO
            } else if ambiguous_count {
                Decimal::new(75, 2)
            } else if extra_scoped {
                Decimal::new(125, 2)
            } else {
                Decimal::ONE
            };
            assert_eq!(private.state.lock().unwrap().positions[&id], net);
            assert!(private.ready.load(Ordering::Acquire));
            assert!(!private.state.lock().unwrap().has_market_notice(id));
            assert!(matches!(
                private.recover(&mut receiver).await,
                Ok(RecoveryOutcome::Complete)
            ));
            assert!(drain_fills().is_empty());
            return;
        }

        if !matches!(case, Submitted | Canceled | CoherentCountsLaggingPosition) {
            assert!(requests.lock().unwrap().iter().any(|target| {
                target.starts_with("/portfolio/fills?") && target.contains("order_id=order-b")
            }));
        }
        let expect_b_fill = matches!(
            case,
            ScopedConflict
                | StaleCountWithValidFill
                | ExtraFillNotice
                | QuietLaggingPosition
                | CoherentCountsLaggingPosition
                | LingeringWrongRow
                | LingeringWrongRowAfterClearance
                | QuantityIncrease
        );
        assert_eq!(
            fills.len(),
            1 + usize::from(expect_b_fill) + usize::from(case == ExtraFillNotice),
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

        if case == ExtraFillNotice {
            assert!(fills.iter().any(|fill| {
                fill.venue_order_id == VenueOrderId::from("order-a")
                    && fill.trade_id == TradeId::from("unrelated-fill")
                    && fill.last_qty == Quantity::from("0.25")
                    && fill.ts_event == timestamp(&Field::Value(first_fill)).unwrap()
            }));
        }

        if expect_b_fill {
            assert!(fills.iter().any(|fill| {
                fill.trade_id == TradeId::from("other-fill")
                    && fill.client_order_id == ClientOrderId::from("client-b")
                    && fill.venue_order_id == VenueOrderId::from("order-b")
                    && fill.last_qty
                        == Quantity::from(if case == QuantityIncrease {
                            "1.00"
                        } else {
                            "0.25"
                        })
            }));
        }

        if matches!(case, ScopedConflict | Submitted | Canceled) {
            assert!(matches!(retry, Ok(RecoveryOutcome::Complete)));
        } else {
            assert!(
                matches!(retry, Ok(RecoveryOutcome::Incomplete(_))),
                "{retry:?}"
            );
            assert!(!private.ready.load(Ordering::Acquire));
        }

        if increase {
            let state = private.state.lock().unwrap();
            let b = &state.orders[&b_client].order;
            assert_eq!(
                b.status(),
                if terms_unavailable {
                    OrderStatus::PendingUpdate
                } else {
                    OrderStatus::PartiallyFilled
                },
            );
            assert_eq!(b.leaves_qty(), Quantity::from("1.00"));
            assert!(state.mutations.contains_key(&b_client));
            assert_eq!(
                state.ledger.balance().unwrap().locked.as_decimal(),
                Decimal::new(135, 2)
            );
        }

        if case == ExtraFillNotice || lagging_position {
            let state = private.state.lock().unwrap();
            assert!(state.has_market_notice(id));
            assert_eq!(state.start, accepted_at);
            assert_eq!(
                state.positions[&id],
                if case == ExtraFillNotice {
                    Decimal::new(125, 2)
                } else {
                    Decimal::ONE
                }
            );

            if lagging_position {
                assert_eq!(position_reports.get(), 0);
            }
        }

        if case == CoherentCountsLaggingPosition {
            let stalled_position = private.recover(&mut receiver).await;
            assert!(
                matches!(stalled_position, Ok(RecoveryOutcome::Incomplete(_))),
                "{stalled_position:?}"
            );
            assert!(drain_fills().is_empty());
            assert_eq!(position_reports.get(), 0);
            assert!(!private.ready.load(Ordering::Acquire));
            assert!(private.state.lock().unwrap().has_market_notice(id));
        }

        if matches!(
            case,
            ScopedCorrection | AccountedCorrection | Submitted | Canceled
        ) {
            assert!(requests.lock().unwrap().iter().any(|target| {
                target.starts_with("/portfolio/fills?")
                    && target.contains("order_id=order-a")
                    && target.contains("exchange_index=3")
                    && target.contains("subaccount=0")
                    && target.contains("min_ts=")
                    && target.contains("max_ts=")
            }));
        }

        let assert_private =
            |b_filled: &str, b_leaves: &str, net: Decimal, locked: Decimal, pending: bool| {
                let state = private.state.lock().unwrap();
                let a = &state.orders[&ClientOrderId::from("client-a")].order;
                let b = &state.orders[&b_client].order;
                assert_eq!(a.filled_qty(), Quantity::from("0.75"));
                assert_eq!(a.leaves_qty(), Quantity::from("1.25"));
                assert_eq!(b.status(), OrderStatus::PartiallyFilled);
                assert_eq!(b.filled_qty(), Quantity::from(b_filled));
                assert_eq!(b.leaves_qty(), Quantity::from(b_leaves));
                assert_eq!(state.positions[&id], net);
                assert_eq!(state.ledger.balance().unwrap().locked.as_decimal(), locked);
                let mut without_b = state.ledger.clone();
                without_b.release(b_client);
                assert_eq!(
                    without_b.balance().unwrap().locked.as_decimal(),
                    Decimal::new(75, 2)
                );
                assert_eq!(state.has_market_notice(id), pending);
            };

        if case == AccountedCorrection {
            let start = private.state.lock().unwrap().start;
            for attempt in [2, 3] {
                requests.lock().unwrap().clear();
                pass.store(attempt, Ordering::SeqCst);
                let stale_count = private.recover(&mut receiver).await;
                assert!(
                    matches!(stale_count, Ok(RecoveryOutcome::Incomplete(_))),
                    "{stale_count:?}"
                );
                let fills = drain_fills();
                assert_eq!(fills.len(), usize::from(attempt == 2));
                if let Some(fill) = fills.first() {
                    assert_eq!(fill.trade_id, TradeId::from("other-fill"));
                    assert_eq!(fill.client_order_id, b_client);
                    assert_eq!(fill.venue_order_id, VenueOrderId::from("order-b"));
                    assert_eq!(fill.last_qty, Quantity::from("0.25"));
                    assert_eq!(fill.ts_event, corrected_at);
                }
                assert_private("0.25", "1.75", Decimal::ONE, Decimal::new(180, 2), true);
                assert_eq!(private.state.lock().unwrap().start, start);
                assert!(!private.ready.load(Ordering::Acquire));
                let observed = requests.lock().unwrap();
                assert!(
                    observed
                        .iter()
                        .all(|target| !target.contains("order_id=order-a"))
                );
                assert!(
                    observed
                        .iter()
                        .any(|target| target.contains("order_id=order-b"))
                );
            }
        }

        requests.lock().unwrap().clear();
        pass.store(
            if case == AccountedCorrection { 4 } else { 2 },
            Ordering::SeqCst,
        );
        let caught_up = private.recover(&mut receiver).await;
        assert!(
            matches!(caught_up, Ok(RecoveryOutcome::Complete)),
            "{caught_up:?}"
        );
        assert!(private.ready.load(Ordering::Acquire));
        {
            let state = private.state.lock().unwrap();
            assert!(!state.has_market_notice(id));
            let a = &state.orders[&ClientOrderId::from("client-a")].order;
            assert_eq!(a.venue_order_id(), Some(VenueOrderId::from("order-a")));
            assert_eq!(
                a.filled_qty(),
                Quantity::from(if earlier_fill || case == ExtraFillNotice {
                    "1.00"
                } else {
                    "0.75"
                }),
            );
        }
        let corrected_fills = drain_fills();
        if terms_unavailable {
            assert_eq!(corrected_fills.len(), 1);
            assert_eq!(corrected_fills[0].trade_id, TradeId::from("other-fill"));
            assert_eq!(
                corrected_fills[0].venue_order_id,
                VenueOrderId::from("order-b")
            );
            assert_eq!(corrected_fills[0].last_qty, Quantity::from("1.00"));
        } else {
            assert!(corrected_fills.is_empty());
        }

        if matches!(case, ScopedOnlyConflict | ExtraFillNotice) || lagging_position {
            assert!(matches!(
                private.recover(&mut receiver).await,
                Ok(RecoveryOutcome::Complete)
            ));
            assert!(drain_fills().is_empty());
        }

        if matches!(
            case,
            ScopedCorrection
                | AccountedCorrection
                | Submitted
                | Canceled
                | LingeringWrongRow
                | LingeringWrongRowAfterClearance
        ) {
            assert!(!requests.lock().unwrap().iter().any(|target| {
                target.starts_with("/portfolio/fills?") && target.contains("order_id=order-a")
            }));
        }

        if case == AccountedCorrection {
            assert_private("0.25", "1.75", Decimal::ONE, Decimal::new(180, 2), false);
            assert!(matches!(
                private.recover(&mut receiver).await,
                Ok(RecoveryOutcome::Complete)
            ));
            assert!(drain_fills().is_empty());
        }

        if case == LingeringWrongRowAfterClearance {
            requests.lock().unwrap().clear();
            pending.send(b_update).unwrap();
            let replay = private.recover(&mut receiver).await;
            assert!(
                matches!(replay, Ok(RecoveryOutcome::Complete)),
                "{replay:?}"
            );
            assert!(drain_fills().is_empty());
            assert!(private.ready.load(Ordering::Acquire));
            assert_private("0.25", "1.75", Decimal::ONE, Decimal::new(180, 2), false);
            let observed = std::mem::take(&mut *requests.lock().unwrap());
            assert!(observed.iter().any(
                |target| target.starts_with("/portfolio/fills?") && target.contains("min_ts=")
            ));
            assert!(observed.iter().all(|target| !target.contains("order_id=")));

            pass.store(3, Ordering::SeqCst);
            pending.send(b_next_update.clone()).unwrap();
            let recovered = private.recover(&mut receiver).await;
            assert!(
                matches!(recovered, Ok(RecoveryOutcome::Complete)),
                "{recovered:?}"
            );
            let fills = drain_fills();
            assert_eq!(fills.len(), 1);
            assert_eq!(fills[0].trade_id, TradeId::from("next-fill"));
            assert_eq!(fills[0].client_order_id, b_client);
            assert_eq!(fills[0].venue_order_id, VenueOrderId::from("order-b"));
            assert_eq!(fills[0].last_qty, Quantity::from("0.25"));
            assert_eq!(
                fills[0].ts_event,
                timestamp(&Field::Value(next_fill)).unwrap()
            );
            assert_private(
                "0.50",
                "1.50",
                Decimal::new(125, 2),
                Decimal::new(165, 2),
                false,
            );
            pending.send(b_next_update).unwrap();
            assert!(matches!(
                private.recover(&mut receiver).await,
                Ok(RecoveryOutcome::Complete)
            ));
            assert!(drain_fills().is_empty());
            assert!(private.ready.load(Ordering::Acquire));
        }

        if case == LingeringWrongRow {
            requests.lock().unwrap().clear();
            pending.send(notice).unwrap();
            let replay = private.recover(&mut receiver).await;
            assert!(
                matches!(replay, Ok(RecoveryOutcome::Complete)),
                "{replay:?}"
            );
            assert!(drain_fills().is_empty());
            assert!(private.ready.load(Ordering::Acquire));
            assert!(!private.state.lock().unwrap().has_market_notice(id));
            assert!(
                !requests
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|target| target.contains("order_id=order-a"))
            );
        }

        if increase {
            let state = private.state.lock().unwrap();
            let order = &state.orders[&ClientOrderId::from("client-b")].order;
            assert_eq!(order.status(), OrderStatus::PartiallyFilled);
            assert!(!state.mutations.contains_key(&b_client));
            assert_eq!(order.leaves_qty(), Quantity::from("1.00"));
            drop(state);
            pass.store(3, Ordering::SeqCst);
            let recovered = private.recover(&mut receiver).await;
            assert!(
                matches!(recovered, Ok(RecoveryOutcome::Complete)),
                "{recovered:?}"
            );
            let fills = drain_fills();
            assert_eq!(fills.len(), 1);
            assert_eq!(fills[0].trade_id, TradeId::from("next-fill"));
            assert_eq!(fills[0].venue_order_id, VenueOrderId::from("order-b"));
            assert_eq!(fills[0].last_qty, Quantity::from("0.25"));
            assert!(matches!(
                private.recover(&mut receiver).await,
                Ok(RecoveryOutcome::Complete)
            ));
            assert!(drain_fills().is_empty());
        }

        private.ws_client.stop().await.unwrap();
        http.abort();
        socket.abort();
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
            let mut recovery = Box::pin(private.recover(&mut receiver));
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
                state.notice(&notice, false).unwrap();
                // Reports admitted before the pass begins its REST reads fall inside its window
                state.reports_admitted = true;
            }

            let (output, _events) = tokio::sync::mpsc::unbounded_channel();
            private.emitter.set_sender(output);
            let (_pending, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let outcome = private.recover(&mut receiver).await;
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

        private.scope_position_notices().await.unwrap();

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
        stream.scope_position_notices().await.unwrap();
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
            let (snapshot, _) = collect_recovery_snapshot(
                &stream.http,
                &stream.config.account_query(),
                recovery_start,
                &[],
                &[],
                || Ok(Default::default()),
                |_| Ok(false),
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
