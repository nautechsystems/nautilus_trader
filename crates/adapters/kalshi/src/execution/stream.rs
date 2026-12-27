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
        IncompleteFillCoverage, OrderPlan, PrivateState, RecoveryContextError, RecoveryNotices,
        Settlement,
    },
    load_definition, reports, timestamp,
};
use crate::{
    common::enums::{MarketStatus, OrderUpdateReason},
    config::KalshiExecutionClientConfig,
    http::{
        client::KalshiHttpClient,
        models::{Field, OrderStatus as VenueStatus},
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
                        self.notice(&message, None, None).unwrap_or_else(|e| {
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
        let mut notices = RecoveryNotices::default();
        self.scope_position_notices(receiver, &mut notices).await?;

        let query = self.config.account_query();

        let CollectedRecovery {
            balance,
            ts_event,
            cash_changed,
            snapshot,
            started_at,
            notices_cutoff,
        } = self.collect(receiver, &query, &mut notices).await?;

        let prepared = self
            .prepare(receiver, &mut notices, &snapshot, started_at)
            .await;

        let (
            settlements,
            PreparedOrders {
                mut plans,
                mut holds,
                incomplete_fills,
            },
        ) = match prepared {
            Ok(prepared) => prepared,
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

        for source in &snapshot.orders {
            state.source_order(source)?;
        }

        plans.retain(|plan| state.plan_is_current(plan));

        // REST can lack notices received after its reads began; those wait for the next pass
        let (coverage, pending) =
            match state.check_recovery_notices(&snapshot, &plans, &notices, u64::MAX) {
                Ok(()) => (Ok(u64::MAX), None),
                Err(e) => (
                    state
                        .check_recovery_notices(&snapshot, &plans, &notices, notices_cutoff)
                        .map(|()| notices_cutoff),
                    Some(e.context("REST lacks notices received after its reads began")),
                ),
            };
        let coverage = coverage.and_then(|covered| {
            anyhow::ensure!(!incomplete_fills, IncompleteFillCoverage);
            Ok(covered)
        });

        holds.extend(pending_holds(&state, &snapshot)?);

        let openings = retry_if_active(
            state.openings(&plans, &snapshot.positions, &settlements),
            cash_changed || notices.received() || incomplete_fills,
        )?;
        let amendments = state.check_amendments(&plans);
        let mapped = plans.iter().all(|plan| plan.mapped);
        state.check_settlements(&plans, &settlements)?;
        let projected = state.preview(&plans, &openings, &settlements)?;
        let positions = self.prepare_positions(&snapshot, &projected)?;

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
        let _ = self.check_preparation(receiver, notices, snapshot, Ok(()));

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
                        let result = self.notice(message, Some(notices), None).map(|_| ());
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
        snapshot: Option<&KalshiExecutionSnapshot>,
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

        if let KalshiWsMessage::UserOrder(data) = message
            && data.msg["last_update_reason"]
                .as_str()
                .and_then(|reason| reason.parse::<OrderUpdateReason>().ok())
                == Some(OrderUpdateReason::PostOnlyCrossCancel)
        {
            state.invalidate();
            let scoped_instrument = |id| {
                self.definitions
                    .read()
                    .expect("instrument definitions lock is not poisoned")
                    .contains_key(&id)
            };

            let consumed = state
                .consume_post_only_cross(
                    &data.msg,
                    &scope,
                    snapshot,
                    &self.emitter,
                    scoped_instrument,
                )
                .inspect_err(|e| {
                    // A primary preparation error can take precedence over delivery failures
                    log::warn!("Kalshi private post-only rejection or balance failed: {e:#}");
                })?;

            if !consumed {
                state.notice_order(&data.msg, recovery.is_some())?;
            }
        } else {
            state.notice(message, recovery.is_some())?;
        }

        if let Some(notices) = recovery {
            notices.record(message)?;
        }

        Ok(true)
    }

    fn check_preparation(
        &self,
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
        notices: &mut RecoveryNotices,
        snapshot: &KalshiExecutionSnapshot,
        mut coverage: anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        while let Ok(event) = receiver.try_recv() {
            match event {
                KalshiWsEvent::Ready { .. } | KalshiWsEvent::Error { .. } => {
                    self.invalidate();
                    anyhow::bail!("private connection changed during preparation")
                }
                KalshiWsEvent::Message { message, .. } => {
                    let result = self
                        .notice(&message, Some(notices), Some(snapshot))
                        .map(|_| ());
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

            let snapshot =
                collect_recovery_snapshot(&http, query, start, &tracked, &owned, |fill| {
                    self.state
                        .lock()
                        .expect("private state lock is not poisoned")
                        .observe_recovery_fill(fill)
                })
                .await?;

            Ok((
                before,
                started_at,
                notices_cutoff,
                snapshot,
                external,
                startup_pending,
            ))
        };

        let (before, started_at, notices_cutoff, mut snapshot, external, startup_pending) = self
            .service_recovery(receiver, collection, |message| {
                self.notice(message, Some(notices), None).map(|_| ())
            })
            .await?;

        // The collected evidence can contradict notices received during the remaining reads
        for id in external {
            if snapshot
                .orders
                .iter()
                .any(|order| order.order_id == id.as_str())
            {
                continue;
            }

            let order = self
                .service_recovery(
                    receiver,
                    async { Ok(http.get_order(id.as_str()).await?.order) },
                    |message| {
                        self.notice(message, Some(notices), Some(&snapshot))
                            .map(|_| ())
                    },
                )
                .await?;
            super::validate_order_scope(&order, query, false)?;
            anyhow::ensure!(
                order.order_id == id.as_str(),
                "external order lookup identity mismatch"
            );
            snapshot.orders.push(order);
        }

        let balance = self
            .service_recovery(
                receiver,
                async { Ok(http.get_account_balance(query).await?) },
                |message| {
                    self.notice(message, Some(notices), Some(&snapshot))
                        .map(|_| ())
                },
            )
            .await?;
        let total = balance.balance_dollars.0;
        anyhow::ensure!(
            total >= Decimal::ZERO && total.normalize().scale() <= 4,
            "invalid Direct cash precision"
        );
        let seconds = u64::try_from(balance.updated_ts).context("negative account timestamp")?;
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
            started_at,
            notices_cutoff,
        })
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
                let result = self
                    .notice(message, Some(notices), Some(snapshot))
                    .map(|_| ());

                if coverage.is_ok() {
                    coverage = result;
                }
                Ok(())
            })
            .await?;

        // Plans hold cancellations against every notice received so far
        self.check_preparation(receiver, notices, snapshot, coverage)?;
        let orders = self.prepare_orders(snapshot, started_at)?;
        Ok((settlements, orders))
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

struct CollectedRecovery {
    balance: Decimal,
    ts_event: UnixNanos,
    cash_changed: bool,
    snapshot: KalshiExecutionSnapshot,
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
    use nautilus_common::{cache::Cache, messages::ExecutionEvent};
    #[cfg(not(all(feature = "simulation", madsim)))]
    use nautilus_core::UUID4;
    use nautilus_core::time::get_atomic_clock_realtime;
    #[cfg(not(all(feature = "simulation", madsim)))]
    use nautilus_model::identifiers::PositionId;
    use nautilus_model::{
        enums::{AccountType, OrderStatus},
        events::OrderEventAny,
        identifiers::ClientOrderId,
        orders::OrderAny,
        types::Currency,
    };
    #[cfg(all(feature = "simulation", madsim))]
    use nautilus_network::dst::net::TcpListener as RecoveryListener;
    use rstest::rstest;
    #[cfg(not(all(feature = "simulation", madsim)))]
    use tokio::net::TcpListener as RecoveryListener;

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
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let snapshot = KalshiExecutionSnapshot {
            orders: Vec::new(),
            fills: Vec::new(),
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: UnixNanos::from(543),
        };
        assert_eq!(
            stream
                .check_preparation(
                    &mut receiver,
                    &mut RecoveryNotices::default(),
                    &snapshot,
                    Ok(())
                )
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

    #[rstest]
    #[case::empty_snapshot(false, false)]
    #[case::empty_snapshot_failed_preparation(false, true)]
    #[case::contradictory_snapshot(true, false)]
    #[case::contradictory_snapshot_failed_preparation(true, true)]
    fn issue_377_preparation_drain_checks_collected_order_evidence(
        #[case] resting: bool,
        #[case] failed: bool,
    ) {
        use nautilus_common::messages::ExecutionEvent;
        use nautilus_model::{
            enums::{OrderSide, OrderStatus, OrderType, TimeInForce},
            events::OrderEventAny,
            orders::builder::OrderTestBuilder,
            types::{Price, Quantity},
        };

        let mut private = stream(&KalshiDataClientConfig::default());
        private.config.exchange_index = 3;
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut row = fixtures["order"]["order"].clone();
        let ticker = row["ticker"].as_str().unwrap();
        let instrument = crate::common::parse::parse_instrument_id(ticker).unwrap();
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument)
            .client_order_id("draining-client".into())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.25"))
            .price(Price::from("0.600000"))
            .time_in_force(TimeInForce::Gtc)
            .post_only(true)
            .build();
        let (event_sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        private.emitter.set_sender(event_sender);

        {
            let mut state = private.state.lock().unwrap();
            state.ledger.refresh(Decimal::TEN, HashMap::new()).unwrap();
            state
                .submit(&mut order, Decimal::ONE, None, &private.emitter)
                .unwrap();
        }

        while events.try_recv().is_ok() {}
        row["client_order_id"] = "draining-client".into();
        row["exchange_index"] = 3.into();
        row["subaccount_number"] = 0.into();
        row["book_side"] = "bid".into();
        row["outcome_side"] = "yes".into();
        row["status"] = "resting".into();
        row["fill_count_fp"] = "0.00".into();
        row["remaining_count_fp"] = "1.25".into();
        row["initial_count_fp"] = "1.25".into();
        row["yes_price_dollars"] = "0.600000".into();
        row["no_price_dollars"] = "0.400000".into();
        let rest_order = serde_json::from_value(row.clone()).unwrap();
        row["status"] = "canceled".into();
        row["remaining_count_fp"] = "0.00".into();
        row["last_update_reason"] = "PostOnlyCrossCancel".into();

        for key in [
            "maker_fees_dollars",
            "taker_fees_dollars",
            "maker_fill_cost_dollars",
            "taker_fill_cost_dollars",
        ] {
            row[key] = "0.000000".into();
        }

        let message = serde_json::from_value(serde_json::json!({
            "type": "user_order",
            "sid": 1,
            "msg": row,
        }))
        .unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        sender
            .send(KalshiWsEvent::Message {
                generation: 0,
                message,
            })
            .unwrap();

        let snapshot = KalshiExecutionSnapshot {
            orders: if resting {
                vec![rest_order]
            } else {
                Vec::new()
            },
            fills: Vec::new(),
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: UnixNanos::from(543),
        };
        let mut notices = RecoveryNotices::default();

        if failed {
            private.confirm_orders_after_failed_preparation(
                &snapshot,
                (0, 0),
                &mut receiver,
                &mut notices,
            );
        } else {
            private
                .check_preparation(&mut receiver, &mut notices, &snapshot, Ok(()))
                .unwrap();
        }

        assert!(receiver.is_empty());
        assert!(notices.received());
        assert!(!private.ready.load(Ordering::Acquire));
        let state = private.state.lock().unwrap();
        let actual = &state.orders[&order.client_order_id()].order;

        if resting {
            assert_eq!(actual.status(), OrderStatus::Submitted);
            assert!(state.has_market_notice(instrument));
            assert_eq!(
                state.ledger.balance().unwrap().locked.as_decimal(),
                Decimal::ONE
            );
            assert!(events.try_recv().is_err());
        } else {
            assert_eq!(actual.status(), OrderStatus::Rejected);
            assert!(!state.has_market_notice(instrument));
            assert_eq!(
                state.ledger.balance().unwrap().locked.as_decimal(),
                Decimal::ZERO
            );
            assert!(
                matches!(events.try_recv().unwrap(), ExecutionEvent::Order(OrderEventAny::Rejected(event)) if event.due_post_only)
            );
            let ExecutionEvent::Account(account) = events.try_recv().unwrap() else {
                panic!("expected the release balance");
            };
            assert!(account.info.is_none());
        }
    }

    fn post_only_submission(private: &PrivateStream, id: &str) -> OrderAny {
        post_only_submission_for(private, id, "CROSS-MARKET.KALSHI".into())
    }

    fn post_only_submission_for(
        private: &PrivateStream,
        id: &str,
        instrument: InstrumentId,
    ) -> OrderAny {
        use nautilus_model::{
            enums::{OrderSide, OrderType, TimeInForce},
            orders::builder::OrderTestBuilder,
            types::{Price, Quantity},
        };

        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument)
            .client_order_id(id.into())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("2.00"))
            .price(Price::from("0.600000"))
            .time_in_force(TimeInForce::Gtc)
            .post_only(true)
            .build();
        private
            .state
            .lock()
            .unwrap()
            .submit(&mut order, Decimal::ONE, None, &private.emitter)
            .unwrap();
        order
    }

    fn post_only_refusal(
        order: &OrderAny,
        client: Option<ClientOrderId>,
        venue: Option<VenueOrderId>,
        reason: &str,
    ) -> KalshiWsMessage {
        let mut msg = serde_json::json!({
            "ticker": order.instrument_id().symbol,
            "client_order_id": client.map_or_default(|id| id.to_string()),
            "exchange_index": 0,
            "subaccount_number": 0,
            "book_side": "bid",
            "outcome_side": "yes",
            "status": "canceled",
            "fill_count_fp": "0.00",
            "remaining_count_fp": "0.00",
            "initial_count_fp": order.quantity().to_string(),
            "yes_price_dollars": "0.600000",
            "no_price_dollars": "0.400000",
            "post_only": true,
            "last_update_reason": reason,
        });

        if let Some(venue) = venue {
            msg["order_id"] = serde_json::json!(venue);
        }
        serde_json::from_value(serde_json::json!({
            "type": "user_order",
            "sid": 1,
            "msg": msg,
        }))
        .unwrap()
    }

    fn post_only_resting_row(order: &OrderAny, venue: VenueOrderId) -> serde_json::Value {
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut row = fixtures["order"]["order"].clone();
        row["order_id"] = serde_json::json!(venue);
        row["client_order_id"] = serde_json::json!(order.client_order_id());
        row["ticker"] = serde_json::json!(order.instrument_id().symbol);
        row["exchange_index"] = 0.into();
        row["subaccount_number"] = 0.into();
        row["book_side"] = "bid".into();
        row["outcome_side"] = "yes".into();
        row["status"] = "resting".into();
        row["fill_count_fp"] = "0.00".into();
        row["initial_count_fp"] = order.quantity().to_string().into();
        row["remaining_count_fp"] = row["initial_count_fp"].clone();
        row["yes_price_dollars"] = "0.600000".into();
        row["no_price_dollars"] = "0.400000".into();
        row
    }

    fn empty_snapshot() -> KalshiExecutionSnapshot {
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        KalshiExecutionSnapshot {
            orders: Vec::new(),
            fills: Vec::new(),
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: get_atomic_clock_realtime().get_time_ns(),
        }
    }

    fn queue_private_message(
        sender: &tokio::sync::mpsc::UnboundedSender<KalshiWsEvent>,
        message: KalshiWsMessage,
    ) {
        sender
            .send(KalshiWsEvent::Message {
                generation: 1,
                message,
            })
            .unwrap();
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    fn issue_377_failed_preparation_surfaces_closed_rejection_receiver() {
        use nautilus_model::enums::OrderStatus;

        if !capture_execution_logs() {
            return;
        }

        let (mut private, events) = funded_order_stream();
        let order = post_only_submission(&private, "closed-receiver-client");
        let id = order.client_order_id();
        let venue = VenueOrderId::from("closed-receiver-venue");
        let cross = post_only_refusal(&order, Some(id), Some(venue), "PostOnlyCrossCancel");
        let mut row = post_only_resting_row(&order, venue);
        row["client_order_id"] = "".into();
        row["status"] = "canceled".into();
        row["remaining_count_fp"] = "0.00".into();
        let row = serde_json::from_value(row).unwrap();
        let snapshot = empty_snapshot();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut notices = RecoveryNotices::default();
        let held = private.state.lock().unwrap().ledger.balance().unwrap();
        assert_eq!(held.locked.as_decimal(), Decimal::ONE);
        drop(events);
        queue_private_message(&sender, cross.clone());
        private.confirm_orders_after_failed_preparation(
            &snapshot,
            (0, 0),
            &mut receiver,
            &mut notices,
        );

        assert!(receiver.is_empty());
        assert!(!notices.received());
        assert!(!private.ready.load(Ordering::Acquire));
        {
            let state = private.state.lock().unwrap();
            assert_eq!(state.orders[&id].order.status(), OrderStatus::Submitted);
            assert!(state.source_order(&row).unwrap().is_none());
            assert_eq!(state.ledger.balance().unwrap(), held);
        }
        CAPTURED_EXECUTION_LOGS.with_borrow(|logs| {
            assert!(
                logs.iter().any(|(level, message)| {
                    *level == log::Level::Warn
                        && message
                            .starts_with("Kalshi private post-only rejection or balance failed:")
                        && message.contains("Failed to send order event")
                }),
                "{logs:?}"
            );
        });

        let (output, mut events) = tokio::sync::mpsc::unbounded_channel();
        private.emitter.set_sender(output);
        queue_private_message(&sender, cross.clone());
        private.confirm_orders_after_failed_preparation(
            &snapshot,
            (0, 0),
            &mut receiver,
            &mut notices,
        );
        assert!(notices.received());
        assert!(matches!(
            events.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Rejected(event))
                if event.client_order_id == id && event.due_post_only
        ));
        assert!(matches!(
            events.try_recv().unwrap(),
            ExecutionEvent::Account(account) if account.balances[0].locked.as_decimal().is_zero()
        ));
        assert!(events.is_empty());
        drop(events);

        // A replay after commitment needs no delivery, even after the receiver closes
        assert!(private.notice(&cross, None, Some(&snapshot)).unwrap());
        let state = private.state.lock().unwrap();
        assert_eq!(state.orders[&id].order.status(), OrderStatus::Rejected);
        assert_eq!(
            state.source_order(&row).unwrap().unwrap().client_order_id(),
            id
        );
        assert_eq!(
            state.ledger.balance().unwrap().locked.as_decimal(),
            Decimal::ZERO
        );
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    #[case::late_refusal(true, true)]
    #[case::lost_response(true, false)]
    #[case::http_only(false, true)]
    #[tokio::test]
    async fn issue_377_delayed_create_outcome_requests_account_refresh(
        #[case] ws_first: bool,
        #[case] refused: bool,
    ) {
        use futures_util::StreamExt;
        use nautilus_model::{
            enums::{OrderSide, OrderType, TimeInForce},
            orders::builder::OrderTestBuilder,
            types::{Price, Quantity},
        };
        use serde_json::Value;

        use super::super::submit;

        let (listener, http_address) = bind_recovery_peer().await;
        let (websocket, ws_address) = bind_recovery_peer().await;
        let transport = KalshiDataClientConfig {
            api_key_id: Some("account-refresh".into()),
            private_key: Some(keys::rsa_pkcs8().into()),
            base_url_http: Some(format!("http://{http_address}").into()),
            base_url_ws: Some(format!("ws://{ws_address}/ws").into()),
            ..Default::default()
        };

        let (created, mut creates) = tokio::sync::mpsc::unbounded_channel();
        let respond = CancellationToken::new();

        let responses = tokio::spawn(serve_recovery_http(listener, {
            let mut fixtures: Value =
                serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
            fixtures["balance"]["balance_dollars"] = "10.0000".into();
            let respond = respond.clone();
            move |target, request| {
                let create = target == "/portfolio/events/orders";
                let body = match target.split('?').next().unwrap() {
                    "/portfolio/events/orders" => &fixtures["reject_post_only"],
                    "/account/limits" => &fixtures["limits"],
                    "/account/endpoint_costs" => &fixtures["costs"],
                    "/portfolio/balance" => &fixtures["balance"],
                    "/historical/cutoff" => &fixtures["cutoff"],
                    "/portfolio/orders" | "/historical/orders" => &fixtures["empty_orders"],
                    "/portfolio/fills" | "/historical/fills" => &fixtures["empty_fills"],
                    "/portfolio/positions" | "/historical/positions" => {
                        &fixtures["empty_positions"]
                    }
                    _ => panic!("unexpected recovery request {target}"),
                }
                .clone();
                let created = created.clone();
                let respond = respond.clone();
                async move {
                    if create {
                        created
                            .send(serde_json::from_slice::<Value>(&request).unwrap())
                            .unwrap();
                        respond.cancelled().await;
                        return refused.then_some((400, body));
                    }
                    Some((200, body))
                }
            }
        }));

        let socket = tokio::spawn(async move {
            let (socket, _) = websocket.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(socket).await.unwrap();
            while peer.next().await.is_some() {}
        });
        let (mut private, mut output) = funded_order_stream();
        private.http = KalshiHttpClient::new_authenticated(&transport).unwrap();
        let (ws, mut receiver) = KalshiWebSocketClient::new(transport).unwrap();
        private.ws_client = ws;
        private.ws_client.connect_private().await.unwrap();
        assert!(matches!(
            receiver.recv().await,
            Some(KalshiWsEvent::Ready { .. })
        ));

        let (mut submission, _, mut refreshes) = submit::tests::pending();
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(submission.definition.id)
            .client_order_id("delayed-create".into())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.25"))
            .price(Price::from("0.600000"))
            .time_in_force(TimeInForce::Gtc)
            .post_only(true)
            .build();
        let id = order.client_order_id();
        let venue = VenueOrderId::from("delayed-venue");
        submission.order = order.clone();
        submission.request = submit::request(&order, None, 0, 0).unwrap();
        let request = serde_json::to_value(&submission.request).unwrap();
        submission.http = private.http.clone();
        submission.emitter = private.emitter.clone();
        submission.state = Arc::clone(&private.state);
        submission.ready = Arc::clone(&private.ready);
        submission.ws_client = private.ws_client.clone();
        submission.epoch = private.ws_client.connection_epoch().unwrap();
        let cross = post_only_refusal(&order, Some(id), Some(venue), "PostOnlyCrossCancel");

        let mut cache = Cache::default();
        cache.add_order(order, None, None, false).unwrap();

        let mut submit = tokio::spawn(submission.run());
        let sent = time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                result = &mut submit => panic!("submission finished before create: {result:?}"),
                sent = creates.recv() => sent.unwrap(),
            }
        })
        .await
        .expect("create request was not received");
        assert_eq!(sent, request);
        let ExecutionEvent::Account(hold) = output.try_recv().unwrap() else {
            panic!("expected submission hold");
        };
        assert_eq!(hold.balances[0].locked.as_decimal(), Decimal::new(75, 2));
        cache.update_account_state(&hold).unwrap();
        let ExecutionEvent::Order(submitted @ OrderEventAny::Submitted(_)) =
            output.try_recv().unwrap()
        else {
            panic!("expected submitted order");
        };
        cache.update_order(&submitted).unwrap();
        assert!(output.is_empty());

        let apply_rejection =
            |output: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
             cache: &mut Cache| {
                let ExecutionEvent::Order(rejected @ OrderEventAny::Rejected(event)) =
                    output.try_recv().unwrap()
                else {
                    panic!("expected post-only rejection");
                };
                assert_eq!(event.client_order_id, id);
                assert!(event.due_post_only);
                cache.update_order(&rejected).unwrap();
                let ExecutionEvent::Account(release) = output.try_recv().unwrap() else {
                    panic!("expected immediate release");
                };
                assert!(release.info.is_none());
                assert!(release.balances[0].locked.as_decimal().is_zero());
                cache.update_account_state(&release).unwrap();
                assert!(output.is_empty());
            };

        if ws_first {
            assert!(private.notice(&cross, None, None).unwrap());
            apply_rejection(&mut output, &mut cache);
            assert_eq!(cache.order(&id).unwrap().status(), OrderStatus::Rejected);
        }
        assert!(refreshes.is_empty());

        // The create reply is gated and there is no periodic stream task
        respond.cancel();
        time::timeout(Duration::from_secs(10), submit)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            refreshes.try_recv(),
            Ok(PrivateStreamCommand::Refresh)
        ));
        assert!(refreshes.is_empty());

        if !ws_first {
            apply_rejection(&mut output, &mut cache);
        }
        assert!(output.is_empty());

        let outcome = time::timeout(Duration::from_secs(10), private.recover(&mut receiver))
            .await
            .unwrap();
        assert!(
            matches!(outcome, Ok(RecoveryOutcome::Complete)),
            "{outcome:?}"
        );
        let ExecutionEvent::Account(recovered) = output.try_recv().unwrap() else {
            panic!("expected recovery account");
        };
        cache.update_account_state(&recovered).unwrap();
        let account = cache.account(&private.emitter.account_id()).unwrap();
        let cached = account.last_event().unwrap();
        assert_eq!(cached.event_id, recovered.event_id);
        assert_eq!(
            cached.info.unwrap()["kalshi_session"],
            private.state.lock().unwrap().session.as_str()
        );
        assert!(cached.balances[0].locked.as_decimal().is_zero());
        assert!(output.is_empty());
        assert!(private.ready.load(Ordering::Acquire));

        if ws_first {
            assert!(private.notice(&cross, None, None).unwrap());
        }
        assert!(output.is_empty());
        assert!(creates.is_empty());
        assert_eq!(cache.order(&id).unwrap().status(), OrderStatus::Rejected);
        assert_eq!(
            private.state.lock().unwrap().orders[&id].order.status(),
            OrderStatus::Rejected
        );
        private.ws_client.stop().await.unwrap();
        responses.abort();
        socket.abort();
    }

    #[rstest]
    fn issue_377_omitted_client_conflict_retains_keyed_partial() {
        use nautilus_model::enums::OrderStatus;

        let (private, mut events) = funded_order_stream();
        let order = post_only_submission(&private, "omitted-client");
        let id = order.client_order_id();
        let venue = VenueOrderId::from("omitted-venue");
        let mut snapshot = empty_snapshot();
        let mut row = post_only_resting_row(&order, venue);
        row["last_update_time"] = "2026-01-01T00:00:00Z".into();
        snapshot
            .orders
            .push(serde_json::from_value(row.clone()).unwrap());
        let mut cross = post_only_refusal(&order, None, Some(venue), "PostOnlyCrossCancel");
        let KalshiWsMessage::UserOrder(data) = &mut cross else {
            unreachable!();
        };
        data.msg.as_object_mut().unwrap().remove("client_order_id");
        data.msg["last_updated_ts_ms"] = 1_767_225_601_000_u64.into();

        while events.try_recv().is_ok() {}
        let held = private.state.lock().unwrap().ledger.balance().unwrap();
        assert_eq!(held.locked.as_decimal(), Decimal::ONE);
        let mut notices = RecoveryNotices::default();
        let e = private
            .notice(&cross, Some(&mut notices), Some(&snapshot))
            .unwrap_err();
        assert!(
            e.to_string().contains("missing field `client_order_id`"),
            "{e:#}"
        );
        assert!(!notices.received());
        assert!(!private.ready.load(Ordering::Acquire));
        assert!(events.is_empty());

        let mut state = private.state.lock().unwrap();
        let cutoff = state.begin_recovery();
        assert_eq!(cutoff, 1);
        assert_eq!(
            state
                .check_order_notices([], cutoff)
                .unwrap_err()
                .to_string(),
            "REST recovery lacks a notified order",
        );
        assert_eq!(
            state
                .check_order_notices(&snapshot.orders, cutoff)
                .unwrap_err()
                .to_string(),
            "REST order does not yet cover notified update time",
        );
        row["client_order_id"] = "".into();
        row["last_update_time"] = "2026-01-01T00:00:02Z".into();
        let newer = serde_json::from_value(row).unwrap();
        assert!(state.source_order(&newer).unwrap().is_none());
        state.check_order_notices([&newer], cutoff).unwrap();
        assert_eq!(state.orders[&id].order.status(), OrderStatus::Submitted);
        assert_eq!(state.ledger.balance().unwrap(), held);
    }

    #[rstest]
    #[case("subaccount", 7.into())]
    #[case("subaccount_number", 7.into())]
    #[case("exchange_index", "3".into())]
    #[case("exchange_index", 4.into())]
    #[case("order_id", "".into())]
    #[case("order_id", serde_json::Value::Null)]
    #[case("client_order_id", 4.into())]
    #[case("client_order_id", serde_json::Value::Null)]
    #[case("ticker", "OTHER-MARKET".into())]
    #[case("status", "resting".into())]
    #[case("book_side", "ask".into())]
    #[case("outcome_side", "no".into())]
    #[case("yes_price_dollars", "0.6100".into())]
    #[case("initial_count_fp", "2.01".into())]
    #[case("fill_count_fp", "0.01".into())]
    #[case("fill_count_fp", 0.into())]
    #[case("fill_count_fp", "-0.01".into())]
    #[case("remaining_count_fp", "0.01".into())]
    #[case("remaining_count_fp", "n/a".into())]
    #[case("taker_fill_cost_dollars", "0.01".into())]
    #[case("maker_fees_dollars", "0.01".into())]
    #[case("post_only", false.into())]
    fn issue_377_contradictory_notice_fields_preserve_funded_hold(
        #[case] key: &str,
        #[case] value: serde_json::Value,
    ) {
        use nautilus_model::enums::OrderStatus;

        let (mut private, mut events) = funded_order_stream();
        private.config.exchange_index = 3;
        let order = post_only_submission(&private, "cross-client");
        let id = order.client_order_id();
        let venue = VenueOrderId::from("cross-order");
        let mut cross = post_only_refusal(&order, Some(id), Some(venue), "PostOnlyCrossCancel");
        let KalshiWsMessage::UserOrder(data) = &mut cross else {
            unreachable!();
        };
        data.msg["subaccount"] = 0.into();
        data.msg["exchange_index"] = 3.into();
        data.msg[key] = value;

        while events.try_recv().is_ok() {}
        let mut state = private.state.lock().unwrap();
        let held = state.ledger.balance().unwrap();
        assert_eq!(held.locked.as_decimal(), Decimal::ONE);
        assert!(
            !state
                .consume_post_only_cross(
                    &data.msg,
                    &private.config.account_query(),
                    None,
                    &private.emitter,
                    |_| false,
                )
                .unwrap()
        );
        assert_eq!(state.orders[&id].order.status(), OrderStatus::Submitted);
        assert_eq!(state.ledger.balance().unwrap(), held);
        assert!(events.is_empty());

        let mut row = post_only_resting_row(&order, venue);
        row["client_order_id"] = "".into();
        assert!(
            state
                .source_order(&serde_json::from_value(row).unwrap())
                .unwrap()
                .is_none()
        );
    }

    #[rstest]
    #[case::partial_by_client(true, Some("cross-client"), "other-order", true, true)]
    #[case::partial_by_venue(true, Some("other-client"), "cross-order", false, true)]
    #[case::fill_pair(false, Some("cross-client"), "cross-order", true, true)]
    #[case::fill_client_only(false, Some("cross-client"), "cross-order", true, false)]
    #[case::fill_venue_only(false, None, "cross-order", false, true)]
    #[case::fill_venue_despite_different_client(
        false,
        Some("other-client"),
        "cross-order",
        true,
        true
    )]
    fn issue_377_admitted_execution_vetoes_private_refusal(
        #[case] order_only: bool,
        #[case] report_client: Option<&str>,
        #[case] report_venue: &str,
        #[case] cross_client: bool,
        #[case] cross_venue: bool,
    ) {
        use nautilus_model::{
            enums::{LiquiditySide, OrderSide, OrderStatus},
            reports::{FillReport, OrderStatusReport},
            types::{Currency, Money, Quantity},
        };

        let (private, mut events) = funded_order_stream();
        let order = post_only_submission(&private, "cross-client");

        while events.try_recv().is_ok() {}
        let id = order.client_order_id();
        let venue = VenueOrderId::from("cross-order");
        let account = private.emitter.account_id();
        let mut cache = Cache::default();
        cache.add_order(order.clone(), None, None, false).unwrap();
        let time = UnixNanos::from(10);
        let later = UnixNanos::from(20);
        let qty = Quantity::from("0.25");

        let (orders, fills) = if order_only {
            (
                vec![
                    OrderStatusReport::new(
                        account,
                        order.instrument_id(),
                        report_client.map(ClientOrderId::from),
                        report_venue.into(),
                        Some(OrderSide::Buy),
                        order.order_type(),
                        order.time_in_force(),
                        OrderStatus::PartiallyFilled,
                        order.quantity(),
                        qty,
                        time,
                        time,
                        time,
                        None,
                    )
                    .with_price(order.price().unwrap())
                    .with_post_only(true),
                ],
                Vec::new(),
            )
        } else {
            (
                Vec::new(),
                vec![FillReport::new(
                    account,
                    order.instrument_id(),
                    report_venue.into(),
                    "cross-trade".into(),
                    OrderSide::Buy,
                    qty,
                    order.price().unwrap(),
                    Money::zero(Currency::USD()),
                    LiquiditySide::Maker,
                    report_client.map(ClientOrderId::from),
                    None,
                    time,
                    time,
                    None,
                )],
            )
        };

        let held = {
            let mut state = private.state.lock().unwrap();
            state.epoch = Some((1, 2));
            let session = state.session.clone();
            state.admit_reports(&cache, &orders, &fills, None).unwrap();
            assert!(state.reports_admitted);
            assert_ne!(state.session, session);
            assert_eq!(state.epoch, None);
            assert_eq!(state.begin_recovery(), 0);
            assert!(!state.reports_admitted);
            let mut barrier = state.barrier.lock().unwrap();
            barrier.observe(&cache, account);
            assert_eq!(barrier.recovery_start(later, time), time);
            let held = state.ledger.balance().unwrap();
            assert_eq!(held.locked.as_decimal(), Decimal::ONE);
            held
        };

        let message = post_only_refusal(
            &order,
            cross_client.then_some(id),
            cross_venue.then_some(venue),
            "PostOnlyCrossCancel",
        );
        let mut recovery = RecoveryNotices::default();
        let result = private.notice(&message, Some(&mut recovery), None);
        let mut state = private.state.lock().unwrap();
        assert_eq!(
            state.orders[&id].order.status(),
            OrderStatus::Submitted,
            "private create must survive",
        );
        assert_eq!(state.orders[&id].order.venue_order_id(), None);
        assert_eq!(
            cache.order_ref(&id).unwrap().status(),
            OrderStatus::Submitted
        );
        assert_eq!(state.ledger.balance().unwrap(), held);
        assert!(events.try_recv().is_err());
        assert!(!private.ready.load(Ordering::Acquire));
        assert_eq!(
            state.barrier.lock().unwrap().recovery_start(later, time),
            time,
        );

        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut row = fixtures["order"]["order"].clone();
        row["order_id"] = serde_json::json!(venue);
        row["client_order_id"] = "".into();
        let row = serde_json::from_value(row).unwrap();
        assert!(state.source_order(&row).unwrap().is_none());

        let cutoff = state.begin_recovery();

        if cross_venue {
            assert!(result.unwrap());
            assert!(recovery.received());
            assert!(state.has_market_notice(order.instrument_id()));
            assert_eq!(cutoff, 1);
            assert_eq!(
                state
                    .check_order_notices([], cutoff)
                    .unwrap_err()
                    .to_string(),
                "REST recovery lacks a notified order",
            );
            assert_ne!(
                state
                    .check_order_notices([&row], cutoff)
                    .unwrap_err()
                    .to_string(),
                "REST recovery lacks a notified order",
            );
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                "private order notification lacks identity",
            );
            assert!(!recovery.received());
            assert!(!state.has_market_notice(order.instrument_id()));
            assert_eq!(cutoff, 0);
        }
    }

    fn funded_order_stream() -> (
        PrivateStream,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let mut private = stream(&KalshiDataClientConfig::default());
        let (sender, events) = tokio::sync::mpsc::unbounded_channel();
        private.emitter.set_sender(sender);
        private
            .state
            .lock()
            .unwrap()
            .ledger
            .refresh(Decimal::TEN, HashMap::new())
            .unwrap();
        (private, events)
    }

    #[rstest]
    #[case("ExpiryCancel")]
    #[case("UnrecognizedCancelReason")]
    fn issue_377_other_reasons_keep_normal_order_recovery(#[case] reason: &str) {
        let (private, mut events) = funded_order_stream();
        let order = post_only_submission(&private, "cross-client");
        let id = order.client_order_id();
        let venue = VenueOrderId::from("cross-order");

        while events.try_recv().is_ok() {}
        let held = private.state.lock().unwrap().ledger.balance().unwrap();
        let message = post_only_refusal(&order, Some(id), Some(venue), reason);
        let mut recovery = RecoveryNotices::default();
        assert!(private.notice(&message, Some(&mut recovery), None).unwrap());
        assert!(recovery.received());
        assert!(!private.ready.load(Ordering::Acquire));

        let mut state = private.state.lock().unwrap();
        assert_eq!(state.orders[&id].order.status(), OrderStatus::Submitted);
        assert_eq!(state.orders[&id].order.venue_order_id(), None);
        assert_eq!(held.locked.as_decimal(), Decimal::ONE);
        assert_eq!(state.ledger.balance().unwrap(), held);
        assert!(state.has_market_notice(order.instrument_id()));
        let cutoff = state.begin_recovery();
        assert_eq!(
            state
                .check_order_notices([], cutoff)
                .unwrap_err()
                .to_string(),
            "REST recovery lacks a notified order",
        );
        assert!(events.try_recv().is_err());
    }

    #[rstest]
    fn issue_377_cross_during_dispatched_amendment_keeps_working_order() {
        use nautilus_common::messages::execution::ModifyOrder;
        use nautilus_core::UUID4;
        use nautilus_model::types::Price;

        use crate::execution::mutation::PendingMutation;

        let (private, mut events) = funded_order_stream();
        let order = post_only_submission(&private, "cross-client");
        let unrelated = post_only_submission(&private, "other-client");
        let id = order.client_order_id();
        let venue = VenueOrderId::from("cross-order");
        let changed_price = Price::from("0.610000");
        let (working, held, command, unrelated) = {
            let mut state = private.state.lock().unwrap();
            state
                .acknowledge(id, venue, order.ts_last(), Decimal::ZERO, &private.emitter)
                .unwrap();
            let working = state.orders[&id].order.clone();
            assert_eq!(working.status(), OrderStatus::Accepted);
            assert!(working.is_open() && working.is_post_only());
            let command = ModifyOrder::new(
                working.trader_id(),
                None,
                working.strategy_id(),
                working.instrument_id(),
                id,
                Some(venue),
                None,
                Some(changed_price),
                None,
                UUID4::new(),
                working.ts_last(),
                None,
                None,
            );
            state.mutations.insert(
                id,
                PendingMutation {
                    command_id: command.command_id,
                    started: command.ts_init,
                    dispatched: true,
                    acknowledgement: None,
                    terms: Some((working.quantity(), changed_price)),
                },
            );
            state.mutations_dispatched.insert(command.command_id);
            (
                working,
                state.ledger.balance().unwrap(),
                command,
                state.orders[&unrelated.client_order_id()].order.clone(),
            )
        };

        while events.try_recv().is_ok() {}
        let message = post_only_refusal(&working, Some(id), Some(venue), "PostOnlyCrossCancel");
        let mut recovery = RecoveryNotices::default();
        assert!(private.notice(&message, Some(&mut recovery), None).unwrap());
        assert!(recovery.received());
        assert!(!private.ready.load(Ordering::Acquire));

        let mut state = private.state.lock().unwrap();
        let actual = &state.orders[&id].order;
        assert_eq!(actual.events_ref(), working.events_ref());
        assert_eq!(actual.status(), OrderStatus::Accepted);
        assert_eq!(actual.price(), working.price());
        assert_eq!(actual.quantity(), working.quantity());
        assert_eq!(actual.venue_order_id(), Some(venue));
        let claim = &state.mutations[&id];
        assert_eq!(claim.command_id, command.command_id);
        assert_eq!(claim.started, command.ts_init);
        assert!(claim.dispatched);
        assert_eq!(claim.terms, Some((order.quantity(), changed_price)));
        assert!(claim.acknowledgement.is_none());
        assert_eq!(
            state.mutations_dispatched,
            HashSet::from([command.command_id])
        );
        assert_eq!(held.locked.as_decimal(), Decimal::TWO);
        assert_eq!(state.ledger.balance().unwrap(), held);
        assert_eq!(
            state.orders[&unrelated.client_order_id()]
                .order
                .events_ref(),
            unrelated.events_ref(),
        );
        assert!(state.has_market_notice(order.instrument_id()));
        let cutoff = state.begin_recovery();
        assert_eq!(
            state
                .check_order_notices([], cutoff)
                .unwrap_err()
                .to_string(),
            "REST recovery lacks a notified order",
        );

        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut row = fixtures["order"]["order"].clone();
        row["order_id"] = serde_json::json!(venue);
        row["client_order_id"] = "".into();
        let row = serde_json::from_value(row).unwrap();
        assert_eq!(
            state.source_order(&row).unwrap().unwrap().client_order_id(),
            id
        );
        assert_ne!(
            state
                .check_order_notices([&row], cutoff)
                .unwrap_err()
                .to_string(),
            "REST recovery lacks a notified order",
        );
        assert!(events.try_recv().is_err());
    }

    #[rstest]
    fn issue_377_unrelated_admitted_execution_allows_one_rejection() {
        use nautilus_model::reports::OrderStatusReport;

        let (private, mut events) = funded_order_stream();
        let order = post_only_submission(&private, "cross-client");
        let other = post_only_submission(&private, "other-client");

        while events.try_recv().is_ok() {}
        let id = order.client_order_id();
        let venue = VenueOrderId::from("cross-order");
        let account = private.emitter.account_id();
        let time = UnixNanos::from(10);
        let mut cache = Cache::default();
        cache.add_order(order.clone(), None, None, false).unwrap();
        cache.add_order(other.clone(), None, None, false).unwrap();

        let report = OrderStatusReport::new(
            account,
            other.instrument_id(),
            Some(other.client_order_id()),
            "other-order".into(),
            Some(other.order_side()),
            other.order_type(),
            other.time_in_force(),
            OrderStatus::PartiallyFilled,
            other.quantity(),
            "0.25".into(),
            time,
            time,
            time,
            None,
        )
        .with_price(other.price().unwrap());
        {
            let mut state = private.state.lock().unwrap();
            state.admit_reports(&cache, &[report], &[], None).unwrap();
            assert!(state.reports_admitted);
            let mut barrier = state.barrier.lock().unwrap();
            barrier.receipt(&order);
            assert!(!barrier.has_cross_conflict(Some(id), Some(venue)));
            assert!(barrier.has_cross_conflict(Some(other.client_order_id()), None));
            assert_eq!(
                state.ledger.balance().unwrap().locked.as_decimal(),
                Decimal::TWO
            );
        }

        let message = post_only_refusal(&order, Some(id), Some(venue), "PostOnlyCrossCancel");
        let mut recovery = RecoveryNotices::default();
        for _ in 0..2 {
            assert!(private.notice(&message, Some(&mut recovery), None).unwrap());
        }
        assert!(recovery.received());
        assert!(!private.ready.load(Ordering::Acquire));
        let state = private.state.lock().unwrap();
        assert!(state.reports_admitted);
        assert_eq!(state.epoch, None);
        assert!(!state.has_market_notice(order.instrument_id()));
        assert_eq!(state.orders[&id].order.status(), OrderStatus::Rejected);
        assert_eq!(
            state.orders[&other.client_order_id()].order.status(),
            OrderStatus::Submitted
        );
        assert!(
            state
                .barrier
                .lock()
                .unwrap()
                .has_cross_conflict(Some(other.client_order_id()), None)
        );
        assert_eq!(
            state.ledger.balance().unwrap().locked.as_decimal(),
            Decimal::ONE
        );
        assert!(
            matches!(events.try_recv().unwrap(), ExecutionEvent::Order(OrderEventAny::Rejected(event)) if event.client_order_id == id && event.due_post_only)
        );
        assert!(
            matches!(events.try_recv().unwrap(), ExecutionEvent::Account(event) if event.balances[0].locked.as_decimal() == Decimal::ONE && event.info.is_none())
        );
        assert!(events.try_recv().is_err());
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

            let snapshot = collect_recovery_snapshot(
                &http,
                &AccountQuery {
                    subaccount: 0,
                    exchange_index: 3,
                },
                start,
                &tracked,
                &owned,
                |_| None,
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
        serve_recovery_http(listener, |target, _| {
            let response = reply(target);
            async move { Some(response.await) }
        })
        .await;
    }

    async fn serve_recovery_http<F>(
        listener: RecoveryListener,
        reply: impl Fn(String, Vec<u8>) -> F,
    ) where
        F: Future<Output = Option<(u16, serde_json::Value)>>,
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
            let length = request
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap_or_default();
            let mut request = vec![0; length];
            socket.read_exact(&mut request).await.unwrap();
            let Some((status, body)) = reply(target, request).await else {
                continue;
            };
            let body = body.to_string();
            let response = format!(
                "HTTP/1.1 {status} Response\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.flush().await.unwrap();
        }
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    thread_local! {
        static CAPTURED_EXECUTION_LOGS: std::cell::RefCell<Vec<(log::Level, String)>> = const {
            std::cell::RefCell::new(Vec::new())
        };
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    fn capture_execution_logs() -> bool {
        use std::process::Command;

        const CAPTURE_CHILD: &str = "NAUTILUS_KALSHI_TEST_EXECUTION_LOG_CAPTURE_CHILD";

        struct Capture;

        impl log::Log for Capture {
            fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
                matches!(
                    metadata.target(),
                    "nautilus_kalshi::execution::context" | "nautilus_kalshi::execution::stream"
                )
            }

            fn log(&self, record: &log::Record<'_>) {
                if self.enabled(record.metadata()) {
                    CAPTURED_EXECUTION_LOGS.with_borrow_mut(|logs| {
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
                "Execution log test failed in its capture process\n{stdout}\n{}",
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
        CAPTURED_EXECUTION_LOGS.with_borrow(|logs| {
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

        if !capture_execution_logs() {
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
            state.invalidate();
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
                 received[last_qty={} last_px={} commission={} liquidity_side={} ts_event_ns={}] \
                 continuing recovery",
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
            assert!(logs[0].1.ends_with("continuing recovery"));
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

        if !capture_execution_logs() {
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

        if !capture_execution_logs() {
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

        if !capture_execution_logs() {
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
        CAPTURED_EXECUTION_LOGS.with_borrow(|logs| {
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

        if !capture_execution_logs() {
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
        CAPTURED_EXECUTION_LOGS.with_borrow(|logs| {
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
        CAPTURED_EXECUTION_LOGS.with_borrow(|logs| {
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

        if !capture_execution_logs() {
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

        if !capture_execution_logs() {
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

        let outcome = private.recover(&mut receiver).await;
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
        let outcome = private.recover(&mut receiver).await;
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

        if !capture_execution_logs() {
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

        let first = private.recover(&mut receiver).await;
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
        let second = private.recover(&mut receiver).await;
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
        let third = private.recover(&mut receiver).await;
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
        let reconnected = private.recover(&mut receiver).await;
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
        let restarted = fresh.recover(&mut receiver).await;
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
            let first = private.recover(&mut receiver).await;
            let fills = drain_fills();

            if case == OrdinaryPartialCount {
                assert!(first.unwrap_err().is::<IncompleteFillCoverage>());
                assert!(fills.is_empty());

                pass.store(1, Ordering::SeqCst);
                let caught_up = private.recover(&mut receiver).await;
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
                    private.recover(&mut receiver).await,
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
                let still_disputed = private.recover(&mut receiver).await.unwrap_err();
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
        let retry = private.recover(&mut receiver).await;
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
            let still_stale = private.recover(&mut receiver).await;
            assert!(
                matches!(still_stale, Ok(RecoveryOutcome::Incomplete(_))),
                "{still_stale:?}"
            );
            assert!(drain_fills().is_empty());
            assert!(!private.ready.load(Ordering::Acquire));
            pass.store(3, Ordering::SeqCst);
        }
        let caught_up = private.recover(&mut receiver).await;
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
                private.recover(&mut receiver).await,
                Ok(RecoveryOutcome::Complete)
            ));
            assert!(drain_fills().is_empty());
        }

        private.ws_client.stop().await.unwrap();
        http.abort();
        socket.abort();
    }

    #[rstest]
    #[case::external_lookup(true, true)]
    #[case::closing_balance(true, false)]
    #[case::client_only_closing_balance(false, false)]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
    async fn issue_377_collected_order_vetoes_cross_during_rest_wait(
        #[case] wire_venue: bool,
        #[case] external_lookup: bool,
    ) {
        use std::sync::atomic::AtomicUsize;

        use futures_util::poll;
        use nautilus_network::dst::task;
        use serde_json::{Value, json};

        time::timeout(Duration::from_secs(10), async {
            let (mut private, mut events) = funded_order_stream();
            let (listener, address) = bind_recovery_peer().await;
            let transport = KalshiDataClientConfig {
                api_key_id: Some("held-recovery".into()),
                private_key: Some(keys::rsa_pkcs8().into()),
                base_url_http: Some(format!("http://{address}").into()),
                ..Default::default()
            };
            private.http = KalshiHttpClient::new_authenticated(&transport).unwrap();
            let order = post_only_submission(&private, "collected-client");
            let id = order.client_order_id();
            let venue = VenueOrderId::from("collected-venue");
            let mut linked = post_only_resting_row(&order, venue);
            linked["last_update_time"] = "2026-01-01T00:00:00Z".into();
            let mut external = linked.clone();
            external["client_order_id"] = "other-client".into();
            external["order_id"] = "other-venue".into();
            let mut unpaired = linked.clone();
            unpaired["client_order_id"] = "".into();
            let unpaired = serde_json::from_value(unpaired).unwrap();

            let held = {
                let mut state = private.state.lock().unwrap();

                if external_lookup {
                    // A known external reservation causes a direct lookup after snapshot collection
                    state.ledger.refresh(
                        Decimal::TEN,
                        HashMap::from([
                            (ReservationId::Client(id), Decimal::ONE),
                            (ReservationId::Venue("other-venue".into()), Decimal::ONE),
                        ]),
                    ).unwrap();
                    state.notice_order(&external, false).unwrap();
                }
                state.ledger.balance().unwrap()
            };
            assert!(held.locked.as_decimal() > Decimal::ZERO);

            while events.try_recv().is_ok() {}
            let blocked = Arc::new(tokio::sync::Notify::new());
            let resume = CancellationToken::new();

            let server = task::spawn(serve_recovery_responses(listener, {
                let blocked = Arc::clone(&blocked);
                let resume = resume.clone();
                let balance_reads = AtomicUsize::new(0);
                let mut fixtures: Value =
                    serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
                fixtures["balance"]["balance_dollars"] = "10.0000".into();
                move |target| {
                    let path = target.split('?').next().unwrap();
                    let hold = if external_lookup {
                        path == "/portfolio/orders/other-venue"
                    } else {
                        path == "/portfolio/balance"
                            && balance_reads.fetch_add(1, Ordering::Relaxed) == 1
                    };
                    let body = match path {
                        "/portfolio/balance" => fixtures["balance"].clone(),
                        "/account/limits" => fixtures["limits"].clone(),
                        "/account/endpoint_costs" => fixtures["costs"].clone(),
                        "/historical/cutoff" => fixtures["cutoff"].clone(),
                        "/portfolio/orders" => json!({"orders": [linked], "cursor": ""}),
                        "/historical/orders" => fixtures["empty_orders"].clone(),
                        "/portfolio/fills" | "/historical/fills" => fixtures["empty_fills"].clone(),
                        "/portfolio/positions" | "/historical/positions" =>
                            fixtures["empty_positions"].clone(),
                        "/portfolio/orders/other-venue" => json!({"order": external}),
                        _ => panic!("unexpected recovery request {target}"),
                    };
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
            let query = private.config.account_query();
            let mut recovery = Box::pin(private.collect(&mut receiver, &query, &mut notices));
            tokio::select! {
                result = &mut recovery => panic!("recovery finished before the held read: {:?}", result.err()),
                () = blocked.notified() => {},
            }
            let mut cross = post_only_refusal(
                &order, Some(id), wire_venue.then_some(venue), "PostOnlyCrossCancel",
            );
            let KalshiWsMessage::UserOrder(data) = &mut cross else {
                unreachable!();
            };
            data.msg["last_updated_ts_ms"] = 1_767_225_601_000_u64.into();
            queue_private_message(&sender, cross);

            if wire_venue {
                assert!(poll!(recovery.as_mut()).is_pending());
            } else {
                let std::task::Poll::Ready(Err(e)) = poll!(recovery.as_mut()) else {
                    panic!("missing wire identity should abort collection");
                };
                assert_eq!(e.to_string(), "private order notification lacks identity");
            }

            {
                let mut state = private.state.lock().unwrap();
                assert_eq!(state.orders[&id].order.status(), OrderStatus::Submitted);
                assert_eq!(state.ledger.balance().unwrap(), held);
                assert!(state.source_order(&unpaired).unwrap().is_none());
                assert_eq!(state.has_market_notice(order.instrument_id()), wire_venue);
                if wire_venue {
                    let mut stale = post_only_resting_row(&order, venue);
                    stale["last_update_time"] = "2026-01-01T00:00:00Z".into();
                    let mut other = stale.clone();
                    other["client_order_id"] = "other-client".into();
                    other["order_id"] = "other-venue".into();
                    let stale = serde_json::from_value(stale).unwrap();
                    let other = serde_json::from_value(other).unwrap();
                    let cutoff = if external_lookup { 2 } else { 1 };
                    assert_eq!(
                        state.check_order_notices([&stale, &other], cutoff).unwrap_err().to_string(),
                        "REST order does not yet cover notified update time",
                    );
                }
            }
            assert!(!private.ready.load(Ordering::Acquire));
            assert!(events.is_empty());

            if wire_venue {
                resume.cancel();
                let collected = recovery.await.unwrap();
                assert_eq!(collected.snapshot.orders.len(), if external_lookup { 2 } else { 1 });
                assert!(notices.received());
            } else {
                drop(recovery);
                assert!(!notices.received());
            }
            server.abort();
        }).await.unwrap();
    }

    #[derive(Clone, Copy)]
    enum HeldReadEvent {
        Cross {
            linked: bool,
            transport_change: bool,
        },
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
                        .notice(&serde_json::from_value(position.clone()).unwrap(), false)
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
    #[case::cross_with_empty_snapshot(
        "/markets/", false, HeldReadEvent::Cross { linked: false, transport_change: false }
    )]
    #[case::cross_with_linked_snapshot(
        "/markets/", false, HeldReadEvent::Cross { linked: true, transport_change: false }
    )]
    #[case::cross_with_transport_change(
        "/markets/", false, HeldReadEvent::Cross { linked: false, transport_change: true }
    )]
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
            let mut snapshot = KalshiExecutionSnapshot {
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
            let (output, mut events) = tokio::sync::mpsc::unbounded_channel();
            private.emitter.set_sender(output);
            let cross = if let HeldReadEvent::Cross { linked, .. } = incoming {
                private.state.lock().unwrap().ledger.refresh(Decimal::TEN, HashMap::new()).unwrap();
                let order = post_only_submission_for(&private, "preparing-client", id);
                let venue = VenueOrderId::from("preparing-venue");
                let mut cross = post_only_refusal(
                    &order, Some(order.client_order_id()), Some(venue), "PostOnlyCrossCancel",
                );
                let KalshiWsMessage::UserOrder(data) = &mut cross else {
                    unreachable!();
                };
                data.msg["exchange_index"] = 2.into();
                data.msg["last_updated_ts_ms"] = 1_767_225_601_000_u64.into();

                let mut covered = post_only_resting_row(&order, venue);
                covered["exchange_index"] = 2.into();
                covered["created_time"] = "2026-01-01T00:00:00Z".into();
                covered["last_update_time"] = covered["created_time"].clone();

                if linked {
                    snapshot.orders.push(serde_json::from_value(covered.clone()).unwrap());
                } else {
                    let mut state = private.state.lock().unwrap();
                    let mut earlier = data.msg.clone();
                    earlier["last_updated_ts_ms"] = 1_767_225_600_000_u64.into();
                    state.notice_order(&earlier, true).unwrap();
                }
                covered["status"] = "canceled".into();
                covered["remaining_count_fp"] = "0.00".into();

                while events.try_recv().is_ok() {}
                Some((order.client_order_id(), venue, cross, covered))
            } else {
                None
            };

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
                    state.notice(&serde_json::from_value(notice.clone()).unwrap(), false)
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
                    match private.recover(&mut receiver).await? {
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
                HeldReadEvent::Cross { linked, transport_change } => {
                    let (client, venue, cross, mut covered) = cross.unwrap();
                    queue_private_message(&sender, cross.clone());
                    assert!(poll!(recovery.as_mut()).is_pending());
                    assert!(!private.ready.load(Ordering::Acquire));
                    {
                        let mut state = private.state.lock().unwrap();
                        let order = &state.orders[&client].order;
                        assert_eq!(
                            order.status(),
                            if linked { OrderStatus::Submitted } else { OrderStatus::Rejected }
                        );
                        assert_eq!(
                            state.ledger.balance().unwrap().locked.as_decimal(),
                            if linked { Decimal::ONE } else { Decimal::ZERO }
                        );
                        assert!(state.has_market_notice(id));
                        assert_eq!(state.epoch, None);
                        assert_ne!(state.session, session);
                        assert!(!state.barrier.lock().unwrap().sealed(id));

                        if !linked {
                            assert_eq!(
                                state.check_order_notices([], 1).unwrap_err().to_string(),
                                "REST recovery lacks a notified order",
                            );
                        }
                    }

                    if !linked {
                        assert!(matches!(
                            events.try_recv().unwrap(),
                            ExecutionEvent::Order(OrderEventAny::Rejected(event)) if event.due_post_only
                        ));
                        assert!(matches!(
                            events.try_recv().unwrap(),
                            ExecutionEvent::Account(event) if event.info.is_none()
                        ));
                    }
                    assert!(events.is_empty());

                    if transport_change {
                        sender.send(KalshiWsEvent::Error {
                            generation: 1,
                            message: "transport lost during preparation".into(),
                        }).unwrap();
                        queue_private_message(&sender, cross);
                        assert_eq!(
                            recovery.await.unwrap_err().to_string(),
                            "private transport changed during recovery",
                        );
                        assert!(!receiver.is_empty());
                        private.confirm_orders_after_failed_preparation(
                            &snapshot, (0, 0), &mut receiver, &mut notices,
                        );
                        assert!(receiver.is_empty());
                    } else {
                        resume.cancel();
                        recovery.await.unwrap();
                        let KalshiWsMessage::UserOrder(notice) = &cross else {
                            unreachable!();
                        };
                        let notified = jiff::Timestamp::from_millisecond(
                            notice.msg["last_updated_ts_ms"].as_i64().unwrap(),
                        ).unwrap();
                        let local_version = private.state.lock().unwrap().orders[&client].order.ts_last();
                        covered["last_update_time"] = jiff::Timestamp::from_nanosecond(
                            i128::from(local_version.as_u64()).max(notified.as_nanosecond()),
                        ).unwrap().to_string().into();

                        let mut covering = empty_snapshot();
                        covering.orders.push(serde_json::from_value(covered).unwrap());
                        let prepared = private.prepare(
                            &mut receiver, &mut notices, &covering, covering.ts_init,
                        ).await.unwrap().1;
                        let [plan] = prepared.plans.as_slice() else {
                            panic!("expected one covering order plan: {:?}", prepared.plans);
                        };
                        assert!(plan.mapped);
                        let mut state = private.state.lock().unwrap();
                        let source = &covering.orders[0];
                        assert_eq!(source.order_id, venue.as_str());
                        assert_eq!(
                            state.source_order(source).unwrap().unwrap().client_order_id(),
                            client,
                        );
                        assert!(state.has_market_notice(id));
                        state.check_recovery_notices(
                            &covering, &prepared.plans, &notices, u64::MAX,
                        ).unwrap();
                    }

                    let state = private.state.lock().unwrap();
                    assert!(state.has_market_notice(id));
                    assert!(!state.barrier.lock().unwrap().sealed(id));
                    assert!(!private.ready.load(Ordering::Acquire));
                    assert!(events.is_empty());
                    http.abort();
                    #[cfg(not(all(feature = "simulation", madsim)))]
                    socket.abort();
                    return;
                }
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
    async fn issue_377_final_close_waits_for_independent_position_coverage() {
        use futures_util::{SinkExt, StreamExt};
        use nautilus_common::{
            cache::Cache,
            clients::DataClient,
            messages::{ExecutionEvent, data::SubscribeInstrumentClose},
        };
        use nautilus_core::UUID4;
        use nautilus_model::{
            data::Data,
            enums::{OrderSide, OrderStatus, OrderType, TimeInForce},
            events::OrderEventAny,
            orders::builder::OrderTestBuilder,
            types::{Price, Quantity},
        };
        use serde_json::{Value, json};
        use tokio_tungstenite::tungstenite::Message;

        use crate::{data::KalshiDataClient, execution::settlement::Registration};

        tokio::time::timeout(Duration::from_secs(15), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let sockets = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

            let transport = KalshiDataClientConfig {
                api_key_id: Some("settlement-test".into()),
                private_key: Some(keys::rsa_pkcs8().into()),
                base_url_http: Some(format!("http://{}", listener.local_addr().unwrap()).into()),
                base_url_ws: Some(format!("ws://{}/ws", sockets.local_addr().unwrap()).into()),
                ..Default::default()
            };

            let mut fixtures: Value =
                serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
            fixtures["balance"]["balance_dollars"] = "10.0001".into();
            let definitions: Value =
                serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
            let market = definitions["definitions"]["settled"]["market"].clone();
            let event = definitions["definitions"]["settled"]["event"].clone();
            let instrument = crate::http::parse::parse_instrument(
                &serde_json::from_value(market.clone()).unwrap(),
                &serde_json::from_value(event.clone()).unwrap(),
                UnixNanos::from(1),
            ).unwrap();
            let id = instrument.id;
            let ts_settled = timestamp(&Field::Value(market["settlement_ts"].as_str().unwrap().parse().unwrap())).unwrap();
            let mut position = fixtures["positions"]["market_positions"][0].clone();
            position["ticker"] = id.symbol.as_str().into();
            position["exchange_index"] = 2.into();
            position["position_fp"] = "0.00".into();
            let covered = Arc::new(AtomicBool::new(false));
            let supply_position = Arc::clone(&covered);
            let server = serve_recovery(listener, Arc::default(), move |target| {
                let path = target.split('?').next().unwrap();
                let body = match path {
                    "/account/limits" => fixtures["limits"].clone(),
                    "/account/endpoint_costs" => fixtures["costs"].clone(),
                    "/portfolio/balance" => fixtures["balance"].clone(),
                    "/historical/cutoff" => fixtures["cutoff"].clone(),
                    "/portfolio/orders" | "/historical/orders" => fixtures["empty_orders"].clone(),
                    "/portfolio/fills" | "/historical/fills" => fixtures["empty_fills"].clone(),
                    "/portfolio/positions" if target.contains("settlement_status=settled") && supply_position.load(Ordering::Acquire) => {
                        json!({"market_positions": [position], "event_positions": [], "cursor": ""})
                    }
                    "/portfolio/positions" | "/historical/positions" => fixtures["empty_positions"].clone(),
                    _ if path.starts_with("/markets/") => json!({"market": market}),
                    _ if path.starts_with("/events/") => json!({"event": event, "markets": []}),
                    _ if path.starts_with("/series/") => definitions["series"].clone(),
                    _ => panic!("unexpected request {target}"),
                };
                (200, body)
            });

            let server = tokio::spawn(server); // tokio-import-ok

            let websocket = tokio::spawn(async move { // tokio-import-ok
                loop {
                    let (socket, _) = sockets.accept().await.unwrap();

                    tokio::spawn(async move { // tokio-import-ok
                        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                        while let Some(Ok(frame)) = ws.next().await {
                            if let Message::Text(frame) = frame {
                                let request: Value = serde_json::from_str(&frame).unwrap();
                                if request["cmd"] == "subscribe" {
                                    let response = json!({
                                        "type": "subscribed",
                                        "id": request["id"],
                                        "msg": {"channel": request["params"]["channels"][0], "sid": 1}
                                    });
                                    ws.send(Message::text(response.to_string())).await.unwrap();
                                }
                            }
                        }
                    });
                }
            });

            let mut private = stream(&transport);
            private.config.exchange_index = 2;
            private.http = KalshiHttpClient::new_authenticated(&transport).unwrap();
            private.definitions.write().unwrap().insert(id, instrument);
            let (ws_client, _transport_events) = KalshiWebSocketClient::new(transport.clone()).unwrap();
            ws_client.connect().await.unwrap();
            private.ws_client = ws_client;
            let (exec_sender, mut exec_events) = tokio::sync::mpsc::unbounded_channel();
            private.emitter.set_sender(exec_sender);
            let (sender, mut data_events) = tokio::sync::mpsc::unbounded_channel();
            let sender: EventSender<_> = sender.into();
            let barrier = Arc::clone(&private.state.lock().unwrap().barrier);
            let _registration = Registration::new(sender.clone(), &barrier);
            let mut data = KalshiDataClient::new("CLOSE-DATA".into(), transport, vec![id], sender).unwrap();

            let mut order = OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(id).client_order_id("cross-at-close".into()).side(OrderSide::Buy)
                .quantity(Quantity::from("1.25")).price(Price::from("0.600000"))
                .time_in_force(TimeInForce::Gtc).post_only(true).build();

            {
                let mut state = private.state.lock().unwrap();
                state.ledger.refresh(Decimal::TEN, HashMap::new()).unwrap();
                state.positions.insert(id, Decimal::ZERO);
                state.submit(&mut order, Decimal::ONE, None, &private.emitter).unwrap();
            }

            data.subscribe_instrument_close(SubscribeInstrumentClose::new(
                id, Some("CLOSE-DATA".into()), None, UUID4::new(), UnixNanos::from(1), None, None,
            )).unwrap();
            data.connect().await.unwrap();
            assert_eq!(barrier.lock().unwrap().requested(), vec![(id, Decimal::ONE, ts_settled)]);
            assert!(!std::iter::from_fn(|| data_events.try_recv().ok()).any(|event| matches!(event, DataEvent::Data(Data::InstrumentClose(_)))));

            let position = serde_json::from_value(json!({
                "type": "market_position", "sid": 2, "msg": {
                    "market_ticker": id.symbol.as_str(), "exchange_index": 2, "subaccount": 0,
                    "position_fp": "0.00", "volume_fp": "0.00",
                    "realized_pnl_dollars": "-0.070007", "fees_paid_dollars": "0.040004"
                }
            })).unwrap();
            assert!(private.notice(&position, None, None).unwrap());
            let cross = serde_json::from_value(json!({
                "type": "user_order", "sid": 3, "msg": {
                    "order_id": "cross-close-venue", "client_order_id": "cross-at-close",
                    "ticker": id.symbol.as_str(), "exchange_index": 2, "subaccount": 0,
                    "book_side": "bid", "outcome_side": "yes", "status": "canceled",
                    "yes_price_dollars": "0.600000", "initial_count_fp": "1.25",
                    "fill_count_fp": "0.00", "remaining_count_fp": "0.00",
                    "last_update_reason": "PostOnlyCrossCancel"
                }
            })).unwrap();
            let (pending, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            pending.send(KalshiWsEvent::Message { generation: 0, message: cross }).unwrap();

            let recovery = private.recover(&mut receiver).await.unwrap();
            assert!(matches!(recovery, RecoveryOutcome::Incomplete(e) if e.to_string() == "REST recovery lacks a notified position"));
            assert_eq!(private.state.lock().unwrap().orders[&order.client_order_id()].order.status(), OrderStatus::Rejected);
            assert!(private.state.lock().unwrap().notices_positions.contains_key(&id));
            assert_eq!(barrier.lock().unwrap().requested(), vec![(id, Decimal::ONE, ts_settled)]);
            assert!(!std::iter::from_fn(|| data_events.try_recv().ok()).any(|event| matches!(event, DataEvent::Data(Data::InstrumentClose(_)))));

            covered.store(true, Ordering::Release);
            assert!(matches!(private.recover(&mut receiver).await.unwrap(), RecoveryOutcome::Complete));

            let mut cache = Cache::default();
            let mut rejections = 0;

            while let Ok(event) = exec_events.try_recv() {
                match event {
                    ExecutionEvent::Account(account) => cache.update_account_state(&account).unwrap(),
                    ExecutionEvent::Order(OrderEventAny::Submitted(_)) => {}
                    ExecutionEvent::Order(OrderEventAny::Rejected(event)) if event.due_post_only => rejections += 1,
                    other => panic!("unexpected event during flat settlement: {other:?}"),
                }
            }

            assert_eq!(rejections, 1);
            let account = cache.account(&private.emitter.account_id()).unwrap();
            assert_eq!(
                account.last_event().unwrap().info.unwrap()["kalshi_session"],
                private.state.lock().unwrap().session.as_str()
            );
            barrier.lock().unwrap().observe(&cache, private.emitter.account_id());

            loop {
                if let DataEvent::Data(Data::InstrumentClose(close)) = data_events.recv().await.unwrap() {
                    assert_eq!(close.instrument_id, id);
                    assert_eq!(close.close_price, Price::from("1.000000"));
                    assert_eq!(close.ts_event, ts_settled);
                    break;
                }
            }

            assert!(barrier.lock().unwrap().requested().is_empty());
            data.disconnect().await.unwrap();
            assert!(!std::iter::from_fn(|| data_events.try_recv().ok()).any(|event| matches!(event, DataEvent::Data(Data::InstrumentClose(_)))));
            private.ws_client.stop().await.unwrap();
            websocket.abort();
            server.abort();
        }).await.unwrap();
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
        assert!(private.notice(&fill_notice, None, None).unwrap());

        let mut position_notice = serde_json::from_str::<serde_json::Value>(include_str!(
            "../../test_data/websocket_messages.json"
        ))
        .unwrap()["position_small"]
            .clone();
        position_notice["msg"]["market_ticker"] = serde_json::json!(id.symbol.as_str());
        let position_notice = serde_json::from_value(position_notice).unwrap();
        assert!(private.notice(&position_notice, None, None).unwrap());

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

        assert!(stream.notice(&notice, None, None).unwrap());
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
                |_| None,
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
