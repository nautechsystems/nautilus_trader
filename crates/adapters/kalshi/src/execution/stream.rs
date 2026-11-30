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
    identifiers::{ClientOrderId, InstrumentId, VenueOrderId},
    instruments::{BinaryOption, InstrumentAny},
    orders::Order,
    reports::PositionStatusReport,
};
use rust_decimal::Decimal;
use tokio_util::sync::CancellationToken;

use super::{
    InstrumentDefinitions, KalshiExecutionSnapshot,
    account::{RefreshTicket, ReservationId},
    collect_recovery_snapshot,
    context::{OrderPlan, PrivateState, RecoveryContextError, RecoveryNotices, Settlement},
    load_definition, reports, timestamp,
};
use crate::{
    common::enums::MarketStatus,
    config::KalshiExecutionClientConfig,
    http::{
        client::KalshiHttpClient,
        models::{Balance, Field, OrderStatus as VenueStatus},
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
                        self.ready.store(false, Ordering::Release);
                        self.state.lock().expect("private state lock is not poisoned").invalidate();
                        true
                    }
                    Some(KalshiWsEvent::Error { message, .. }) => {
                        self.ready.store(false, Ordering::Release);
                        self.state.lock().expect("private state lock is not poisoned").invalidate();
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
                Ok(RecoveryOutcome::Applied) => {
                    if let Some(startup) = startup.take() {
                        let _ = startup.send(Ok(()));
                    }
                }
                Ok(RecoveryOutcome::Superseded) => {
                    log::debug!("Kalshi account refresh superseded by local submission activity");
                }
                Err(e) => {
                    let fatal = e.downcast_ref::<RecoveryContextError>().is_some();
                    self.ready.store(false, Ordering::Release);
                    self.state
                        .lock()
                        .expect("private state lock is not poisoned")
                        .invalidate();
                    log::warn!("Kalshi private recovery remains incomplete: {e}");

                    if fatal && let Some(startup) = startup.take() {
                        let _ = startup.send(Err(e));
                        break;
                    }
                }
            }
        }

        self.ready.store(false, Ordering::Release);
        self.state
            .lock()
            .expect("private state lock is not poisoned")
            .invalidate();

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

        let (refresh_ticket, cash_initialized) = {
            let state = self
                .state
                .lock()
                .expect("private state lock is not poisoned");

            (
                state.ledger.begin_refresh(),
                !state.ledger.total_is_unknown(),
            )
        };

        let mut notices = RecoveryNotices::default();
        let CollectedRecovery {
            balance,
            cash_changed,
            snapshot,
            started_at,
        } = self
            .collect(receiver, &query, cash_initialized, &mut notices)
            .await?;
        anyhow::ensure!(
            balance.balance_dollars.0 >= Decimal::ZERO
                && balance.balance_dollars.0.normalize().scale() <= 4,
            "invalid Direct cash precision"
        );
        let seconds = u64::try_from(balance.updated_ts).context("negative account timestamp")?;
        let nanos = seconds
            .checked_mul(1_000_000_000)
            .context("account timestamp overflow")?;
        let ts_event = UnixNanos::from(nanos);

        let (settlements, plans, mut holds, pending_holds) = async {
            let settlements = self.prepare_settlements(&snapshot).await?;
            self.load_definitions(&snapshot, &settlements).await?;
            let (plans, holds) = retry_if_cash_changed(
                self.prepare_orders(&snapshot, started_at).await,
                cash_changed,
            )?;

            let pending_holds = self.prepare_pending_holds(&snapshot).await?;
            self.check_preparation(receiver, &mut notices)?;
            Ok::<_, anyhow::Error>((settlements, plans, holds, pending_holds))
        }
        .await
        .inspect_err(|_| {
            self.confirm_orders_after_failed_preparation(
                &snapshot,
                epoch,
                refresh_ticket,
                receiver,
                &mut notices,
            );
        })?;

        notices.check_cash_initialized(cash_initialized)?;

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

        for source in &snapshot.orders {
            state.source_order(source)?;
        }

        let stale = match state.ledger.check_refresh(refresh_ticket) {
            Ok(()) => {
                state.check_notices(&snapshot, &plans, &notices)?;
                None
            }
            Err(e)
                if !cash_changed
                    && settlements.is_empty()
                    && state.epoch == Some(epoch)
                    && self.ready.load(Ordering::Acquire)
                    && state.ledger.refresh_locally_superseded(refresh_ticket) =>
            {
                Some(e)
            }
            Err(e) => return Err(e),
        };

        holds.extend(pending_holds.into_iter().filter_map(|(id, hold)| {
            state
                .orders
                .get(&id)
                .filter(|context| !context.order.is_closed())
                .map(|_| (ReservationId::Client(id), hold))
        }));

        let openings = retry_if_cash_changed(
            state.openings(&plans, &snapshot.positions, &settlements),
            cash_changed,
        )?;
        let amendments = state.check_amendments(&plans);
        let mapped = plans.iter().all(|plan| plan.mapped);
        state.check_settlements(&plans, &settlements)?;
        let (_, projected) = state.preview(
            &plans,
            &openings,
            &settlements,
            balance.balance_dollars.0,
            cash_changed,
            &mut holds,
        )?;
        let positions = self.prepare_positions(&snapshot, &projected)?;
        let exposure_changed =
            projected != state.positions || external_leaves != state.external_leaves;

        if let Some(error) = stale {
            // Keep the existing ledger and session when they already cover this pass
            anyhow::ensure!(
                !exposure_changed
                    && amendments.is_ok()
                    && plans.iter().all(OrderPlan::can_defer)
                    && state.ledger.covers(balance.balance_dollars.0, &holds),
                error
            );
            return Ok(RecoveryOutcome::Superseded);
        }

        if exposure_changed
            || !state.ledger.matches(balance.balance_dollars.0, &holds)
            || plans.iter().any(OrderPlan::has_events)
        {
            self.ready.store(false, Ordering::Release);
            state.invalidate();
        }

        state.positions = openings;
        state.apply_plans(plans, &self.emitter)?;

        for Settlement {
            instrument_id: id,
            value,
            ts_event: ts_settled,
            ..
        } in settlements
        {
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

        let ticket = state.ledger.begin_refresh();
        state
            .ledger
            .apply_refresh(ticket, balance.balance_dollars.0, holds)?;
        state.external_leaves = external_leaves;

        state.publish_balance(&self.emitter, ts_event)?;
        state.epoch = Some(epoch);
        if mapped {
            state.clear_notices();
            state.advance_recovery(started_at);
        }

        if let Err(e) = &amendments {
            log::debug!("Kalshi command admission remains blocked: {e}");
        }

        self.ready.store(amendments.is_ok(), Ordering::Release);
        Ok(RecoveryOutcome::Applied)
    }

    async fn prepare_pending_holds(
        &self,
        snapshot: &KalshiExecutionSnapshot,
    ) -> anyhow::Result<Vec<(ClientOrderId, Decimal)>> {
        let missing: Vec<_> = {
            let state = self
                .state
                .lock()
                .expect("private state lock is not poisoned");
            state
                .orders
                .values()
                .map(|context| &context.order)
                .filter(|order| !order.is_closed())
                .filter(|order| {
                    !snapshot.orders.iter().any(|source| {
                        source.client_order_id == order.client_order_id().as_str()
                            || order
                                .venue_order_id()
                                .is_some_and(|id| id.as_str() == source.order_id)
                    })
                })
                .cloned()
                .collect()
        };

        let mut holds = Vec::with_capacity(missing.len());
        for order in missing {
            holds.push((
                order.client_order_id(),
                self.hold(
                    order.instrument_id(),
                    order.order_side(),
                    order.leaves_qty().as_decimal(),
                    order
                        .price()
                        .context("pending order lacks price")?
                        .as_decimal(),
                )
                .await?,
            ));
        }

        Ok(holds)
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
        ticket: RefreshTicket,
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

        if state.ledger.check_refresh(ticket).is_err() {
            return;
        }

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

        let _ = state.check_order_notices(orders);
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

        self.ready.store(false, Ordering::Release);
        let mut state = self
            .state
            .lock()
            .expect("private state lock is not poisoned");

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
                    self.ready.store(false, Ordering::Release);
                    self.state
                        .lock()
                        .expect("private state lock is not poisoned")
                        .invalidate();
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

    async fn collect(
        &self,
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
        query: &AccountQuery,
        cash_initialized: bool,
        notices: &mut RecoveryNotices,
    ) -> anyhow::Result<CollectedRecovery> {
        let http = self.http.clone();
        let collection = async {
            let before = http.get_account_balance(query).await?;
            let started_at = get_atomic_clock_realtime().get_time_ns();

            let (start, tracked, owned, external): (_, Vec<_>, Vec<_>, Vec<_>) = {
                let state = self
                    .state
                    .lock()
                    .expect("private state lock is not poisoned");

                (
                    state.start,
                    state.recovery_targets(),
                    state
                        .orders
                        .values()
                        .filter(|context| !context.order.is_closed())
                        .map(|context| context.order.clone())
                        .collect(),
                    state.external_order_notices(),
                )
            };

            let mut snapshot =
                collect_recovery_snapshot(&http, query, start, &tracked, &owned).await?;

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

            let after = http.get_account_balance(query).await?;

            // The breakdown spans all subaccounts; these balances follow the selected scope
            let cash_changed = before.balance_dollars != after.balance_dollars;
            anyhow::ensure!(
                cash_changed || before.balance == after.balance,
                "Kalshi account changed during recovery without matching dollar evidence"
            );
            anyhow::ensure!(
                !cash_changed || cash_initialized,
                "Kalshi account changed during recovery before cash was initialized"
            );

            if !cash_initialized {
                for fill in &snapshot.fills {
                    anyhow::ensure!(
                        timestamp(&fill.created_time)? <= started_at,
                        "private fill arrived during recovery before cash was initialized"
                    );
                }
            }

            Ok(CollectedRecovery {
                balance: after,
                cash_changed,
                snapshot,
                started_at,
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
                result = &mut collection => {
                    let result = result?;
                    notices.check_cash_initialized(cash_initialized)?;
                    return Ok(result);
                }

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

    async fn prepare_orders(
        &self,
        snapshot: &KalshiExecutionSnapshot,
        started_at: UnixNanos,
    ) -> anyhow::Result<(Vec<OrderPlan>, HashMap<ReservationId, Decimal>)> {
        let mut holds = HashMap::new();
        let mut plans = Vec::new();

        for source in &snapshot.orders {
            let id = crate::common::parse::parse_instrument_id(&source.ticker)?;
            let definition = self
                .instrument_definition(&id)
                .context("private definition missing")?;

            let context = {
                let state = self
                    .state
                    .lock()
                    .expect("private state lock is not poisoned");

                anyhow::ensure!(
                    state.source_order(source)?.is_some()
                        || source.fill_count_fp.0 <= Decimal::ZERO
                        || self.instruments.contains(&id),
                    "external fill instrument must be loaded before execution connects"
                );
                state.recovery_order(source, &definition, &self.emitter, started_at)?
            };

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
                        && snapshot
                            .fills
                            .iter()
                            .all(|fill| fill.order_id != source.order_id),
                    RecoveryContextError::Order
                );

                if source.status != VenueStatus::Resting {
                    continue;
                }

                let side = reports::direction(source.book_side, source.outcome_side)?;
                let venue_id = VenueOrderId::new_checked(&source.order_id)?;
                holds.insert(
                    ReservationId::Venue(venue_id),
                    self.hold(
                        id,
                        side,
                        source.remaining_count_fp.0,
                        source.yes_price_dollars.0,
                    )
                    .await?,
                );

                continue;
            };

            let mut fills = Vec::new();

            for fill in snapshot
                .fills
                .iter()
                .filter(|fill| fill.order_id == source.order_id)
            {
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

            let plan = self
                .state
                .lock()
                .expect("private state lock is not poisoned")
                .plan_recovered_order(
                    source,
                    &fills,
                    &definition,
                    &self.emitter,
                    snapshot.ts_init,
                    context.clone(),
                )?;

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
                    self.hold(id, context.order_side(), qty, price).await?,
                );
            }

            if let Some(plan) = plan {
                plans.push(plan);
            }
        }

        Ok((plans, holds))
    }

    async fn hold(
        &self,
        instrument_id: InstrumentId,
        side: OrderSide,
        qty: Decimal,
        price: Decimal,
    ) -> anyhow::Result<Decimal> {
        let definition = self
            .instrument_definition(&instrument_id)
            .context("pending order instrument metadata is missing")?;
        super::account::hold(&self.http, &definition, side, qty, price).await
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
    Applied,
    Superseded,
}

struct CollectedRecovery {
    balance: Balance,
    cash_changed: bool,
    snapshot: KalshiExecutionSnapshot,
    started_at: UnixNanos,
}

fn retry_if_cash_changed<T>(result: anyhow::Result<T>, cash_changed: bool) -> anyhow::Result<T> {
    match result {
        Err(e) if cash_changed && e.is::<RecoveryContextError>() => {
            anyhow::bail!("Kalshi cash changed during recovery: {e}")
        }
        result => result,
    }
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
        let session = state.lock().unwrap().session.clone();
        let ticket = state.lock().unwrap().ledger.begin_refresh();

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
        assert!(state.lock().unwrap().ledger.check_refresh(ticket).is_err());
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

        let ticket = private.state.lock().unwrap().ledger.begin_refresh();
        let mut notices = RecoveryNotices::default();

        private.confirm_orders_after_failed_preparation(
            &snapshot,
            (0, 0),
            ticket,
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
                .check_notices(&snapshot, &[], &notices)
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
        let result = private.prepare_orders(&snapshot, snapshot.ts_init).await;

        if delayed {
            assert_eq!(
                result.err().unwrap().to_string(),
                "private order fill coverage is incomplete"
            );
        } else {
            let (plans, holds) = result.unwrap();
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
                .await
                .err()
                .unwrap()
                .to_string(),
            "external fill instrument must be loaded before execution connects"
        );
        assert!(output.try_recv().is_err());
        assert!(private.state.lock().unwrap().ledger.total_is_unknown());
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[rstest]
    #[case::matching(None, None)]
    #[case::wrong_event(Some("WRONG-EVENT"), None)]
    #[case::wrong_series(None, Some("WRONG-SERIES"))]
    #[tokio::test]
    async fn reservation_fees_require_matching_response_identities(
        #[case] event_ticker: Option<&'static str>,
        #[case] series_ticker: Option<&'static str>,
    ) {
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
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

        let transport = KalshiDataClientConfig {
            base_url_http: Some(format!("http://{}", listener.local_addr().unwrap()).into()),
            ..Default::default()
        };

        let mut response_event = definitions["definitions"]["live"]["event"].clone();
        let mut response_series = definitions["series"].clone();

        if let Some(ticker) = event_ticker {
            response_event["event_ticker"] = ticker.into();
        }

        if let Some(ticker) = series_ticker {
            response_series["series"]["ticker"] = ticker.into();
        }

        let observed = Arc::new(Mutex::new(Vec::new()));

        let server = serve_recovery(listener, observed, move |target| {
            if target.starts_with("/events/") {
                (
                    200,
                    serde_json::json!({"event": response_event, "markets": []}),
                )
            } else {
                assert!(target.starts_with("/series/"));
                (200, response_series.clone())
            }
        });

        let server = tokio::spawn(server); // tokio-import-ok
        let private = stream(&transport);
        let id = instrument.id;
        private.definitions.write().unwrap().insert(id, instrument);
        let result = private
            .hold(id, OrderSide::Buy, Decimal::ONE, Decimal::new(6001, 4))
            .await;
        server.abort();

        match (event_ticker, series_ticker) {
            (Some(_), _) => assert_eq!(
                result.unwrap_err().to_string(),
                "fee event identity mismatch"
            ),
            (_, Some(_)) => assert_eq!(
                result.unwrap_err().to_string(),
                "fee series identity mismatch"
            ),
            (None, None) => assert_eq!(result.unwrap(), Decimal::new(6277, 4)),
        }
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
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

        let transport = KalshiDataClientConfig {
            base_url_http: Some(format!("http://{}", listener.local_addr().unwrap()).into()),
            ..Default::default()
        };

        let server = serve_recovery(listener, Arc::new(Mutex::new(Vec::new())), move |target| {
            if target.starts_with("/events/") {
                (200, serde_json::json!({"event": event, "markets": []}))
            } else {
                assert!(target.starts_with("/series/"));
                (200, definitions["series"].clone())
            }
        });

        let server = tokio::spawn(server); // tokio-import-ok
        let mut private = stream(&transport);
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

        let (plans, holds) = private
            .prepare_orders(&snapshot, snapshot.ts_init)
            .await
            .unwrap();

        assert_eq!(plans.len(), 1);
        assert!(plans[0].mapped);
        assert_eq!(
            plans[0].hold_terms(),
            (Decimal::new(125, 2), Decimal::new(7, 1))
        );
        assert_eq!(
            holds,
            HashMap::from([(ReservationId::Client(client_id), Decimal::new(9095, 4))])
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

        let (plans, holds) = private
            .prepare_orders(&snapshot, snapshot.ts_init)
            .await
            .unwrap();
        server.abort();

        assert_eq!(plans.len(), 1);
        assert!(plans[0].mapped);
        assert_eq!(
            plans[0].hold_terms(),
            (Decimal::new(120, 2), Decimal::new(7, 1))
        );
        assert_eq!(
            holds,
            HashMap::from([(ReservationId::Client(client_id), Decimal::new(87312, 5))])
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

            let snapshot = collect_recovery_snapshot(
                &http,
                &AccountQuery {
                    subaccount: 0,
                    exchange_index: 3,
                },
                start,
                &tracked,
                &owned,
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
    #[rstest]
    #[case::transport_epoch(false)]
    #[case::settlement_signature(true)]
    #[tokio::test]
    async fn stale_recovery_cannot_publish_or_block_settlement(#[case] settlement: bool) {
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
                let ticket = state.ledger.begin_refresh();
                state.ledger.apply_refresh(ticket, Decimal::new(10001, 4), HashMap::new()).unwrap();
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
                let ticket = state.ledger.begin_refresh();
                state.ledger.reserve(ClientOrderId::from("overlap"), Decimal::new(1, 1)).unwrap();
                state.ledger.check_refresh(ticket).unwrap_err().to_string()
            } else {
                ws_client.stop().await.unwrap();
                ws_client.connect().await.unwrap();
                assert_ne!(ws_client.connection_epoch(), Some(epoch));
                "private connection changed during recovery".to_owned()
            };

            resume.notify_one();
            assert_eq!(recovery.await.unwrap_err().to_string(), expected);
            assert!(events.try_recv().is_err(), "stale recovery emitted account state");

            if settlement {
                let barrier = Arc::clone(&private.state.lock().unwrap().barrier);
                assert!(!barrier.lock().unwrap().is_blocked());
                let (_pending, mut receiver) = tokio::sync::mpsc::unbounded_channel();
                assert_eq!(private.recover(&mut receiver).await.unwrap_err().to_string(), "settlement signature changed");
                assert!(barrier.lock().unwrap().is_blocked());
                assert!(events.try_recv().is_err());
            }

            ws_client.stop().await.unwrap();
            http.abort();
            sockets.abort();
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
            let snapshot = collect_recovery_snapshot(
                &stream.http,
                &stream.config.account_query(),
                recovery_start,
                &[],
                &[],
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
