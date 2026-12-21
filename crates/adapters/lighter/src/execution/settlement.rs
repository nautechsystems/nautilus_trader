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
    cell::RefCell,
    collections::BTreeSet,
    num::NonZeroU64,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use nautilus_common::{
    cache::{Cache, OrderRef},
    live::{runner::try_get_data_event_sender, sender::EventSender, timer::LiveTimer},
    messages::{
        DataEvent, ExecutionReport,
        execution::{GenerateFillReports, GenerateOrderStatusReports},
    },
    runner::try_get_time_event_sender,
    timer::TimeEventCallback,
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos, time::AtomicTime};
use nautilus_live::{ExecutionClientCore, ExecutionEventEmitter};
use nautilus_model::{
    data::{Data, InstrumentClose},
    enums::{InstrumentCloseType, OrderSide, OrderStatus, PositionSide},
    identifiers::{AccountId, InstrumentId, TradeId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    orders::Order,
    position::PositionReplayEvent,
    reports::{FillReport, OrderStatusReport},
    types::{Price, Quantity},
};
use parking_lot::Mutex;
use rust_decimal::Decimal;

use super::{
    LighterExecutionClient,
    binary_options::{BinaryOptionExecutionState, is_binary_option_in_payout},
    reports::{
        LighterReportClient, OrderReportSweep, execution_instruments_pending_with_events,
        finish_order_reports,
    },
};
use crate::{
    common::{
        credential::scrub_auth,
        enums::LighterMarketStatus,
        parse::parse_optional_millis_to_nanos,
        settlement::{BinaryOptionCloseBarrier, authorize_and_publish_close},
        symbol::{MarketRegistry, binary_option_market_id_from_instrument_id},
    },
    config::LighterBinaryOptionsConfig,
    http::models::LighterTrade,
    websocket::dispatch::{TradeDedupSource, WsDispatchState},
};

const SETTLEMENT_OBSERVE_INTERVAL: DurationNanos = DurationNanos::from_secs(1);
const SETTLEMENT_REST_INTERVAL: DurationNanos = DurationNanos::from_secs(30);
const SETTLEMENT_ACCOUNT: i64 = 281_474_976_710_655;
const SETTLEMENT_CASH_PRECISION: u32 = 6;

impl LighterExecutionClient {
    pub(super) fn start_binary_option_settlement(&mut self) -> anyhow::Result<()> {
        if self.binary_option_close_registration.is_none()
            || self.binary_option_settlement_timer.is_some()
        {
            return Ok(());
        }

        let (Some(time_sender), Some(data_sender), Some(credential)) = (
            try_get_time_event_sender(),
            try_get_data_event_sender(),
            &self.credential,
        ) else {
            return Ok(());
        };

        let account_index = credential.account_index();
        let client = self.order_report_client();
        let core = self.core.clone();
        let clock = self.clock;
        let dispatch = self.dispatch.clone();
        let emitter = self.emitter.clone();
        let barrier = Arc::clone(&self.dispatch.bo_settlement);
        let registry = Arc::clone(&self.registry);
        let state = self.binary_option_state.clone();
        let epoch = self.ws_client.connection_epoch_atomic();
        barrier.lock().set_connection_epoch(Arc::clone(&epoch));
        let (request_tx, request_rx) = tokio::sync::mpsc::channel(1);
        let (evidence_tx, evidence_rx) = tokio::sync::mpsc::channel(1);

        self.pending_tasks.spawn(collect_settlements(
            client,
            account_index,
            clock,
            Arc::clone(&epoch),
            request_rx,
            evidence_tx,
        ))?;

        let cancellation = self.cancellation_token.clone();

        let local = RefCell::new(SettlementWork {
            core,
            dispatch,
            emitter,
            registry,
            state,
            barrier,
            data_sender,
            request_tx,
            evidence_rx,
            requested: false,
            collect_after: UnixNanos::default(),
            pending: AHashMap::new(),
        });

        let callback = TimeEventCallback::RustLocal(Rc::new(move |_| {
            if !cancellation.is_cancelled() {
                local
                    .borrow_mut()
                    .tick(epoch.load(Ordering::Acquire), clock.get_time_ns());
            }
        }));

        let mut timer = LiveTimer::new(
            format!("lighter-settlement-{}", self.core.client_id)
                .as_str()
                .into(),
            NonZeroU64::new(SETTLEMENT_OBSERVE_INTERVAL.as_u64())
                .expect("nonzero settlement interval"),
            clock.get_time_ns(),
            None,
            callback,
            false,
            Some(time_sender),
        );

        timer.start();
        self.binary_option_settlement_timer = Some(timer);
        Ok(())
    }
}

struct SettlementWork {
    core: ExecutionClientCore,
    dispatch: WsDispatchState,
    emitter: ExecutionEventEmitter,
    registry: Arc<MarketRegistry>,
    state: BinaryOptionExecutionState,
    barrier: Arc<Mutex<BinaryOptionCloseBarrier>>,
    data_sender: EventSender<DataEvent>,
    request_tx: tokio::sync::mpsc::Sender<Vec<i64>>,
    evidence_rx: tokio::sync::mpsc::Receiver<(u64, Option<SettlementEvidence>)>,
    requested: bool,
    collect_after: UnixNanos,
    pending: AHashMap<InstrumentId, (u64, PendingSettlement)>,
}

impl SettlementWork {
    fn tick(&mut self, epoch: u64, now: UnixNanos) {
        self.publish_ready(epoch, now);
        self.replay_collected(epoch);

        if self.requested || now < self.collect_after {
            return;
        }

        self.collect_after = now.saturating_add(SETTLEMENT_REST_INTERVAL);
        self.republish_cached_closes();
        let markets = self.markets(now);
        if !markets.is_empty() {
            self.requested = self.request_tx.try_send(markets).is_ok();
        }
    }

    fn republish_cached_closes(&self) {
        let cache = self.core.cache();
        let ids: AHashSet<_> = cache
            .positions_open_refs(
                Some(&self.core.venue),
                None,
                None,
                Some(&self.core.account_id),
                None,
            )
            .iter()
            .map(|position| position.instrument_id)
            .collect();

        for id in ids {
            if let Some(close) = cache.instrument_close(&id)
                && close.close_type == InstrumentCloseType::ContractExpired
                && matches!(cache.instrument(&id), Some(InstrumentAny::BinaryOption(_)))
            {
                // The engine uses the cached terms to finish settling any position still open.
                if self
                    .data_sender
                    .send(DataEvent::Data(Data::InstrumentClose(*close)))
                    .is_err()
                {
                    log::error!(
                        "Could not republish cached Lighter settlement for {id}: receiver closed"
                    );
                }
            }
        }
    }

    fn publish_ready(&mut self, epoch: u64, now: UnixNanos) {
        if self.pending.is_empty() {
            return;
        }

        let events = self.dispatch.order_events.lock();
        let active = execution_instruments_pending_with_events(&self.core, &self.dispatch, &events);
        self.pending.retain(|id, (generation, pending)| {
            let cache = self.core.cache();
            if *generation != epoch || cache.instrument_close(id).is_some() {
                return false;
            }

            if active.contains(id)
                || !pending.is_applied(&cache, self.core.account_id)
                || unowned_executions_pending(&cache, &self.dispatch, *id, self.core.account_id)
            {
                return self.requested || now < self.collect_after;
            }

            drop(cache);

            match authorize_and_publish_close(
                &self.data_sender,
                &self.barrier,
                pending.close,
                pending.receipt_revision,
                epoch,
            ) {
                Err(e) => log::error!("Could not publish Lighter settlement for {id}: {e:#}"),
                Ok(_) => log::debug!(
                    "Reconciled Lighter settlement for {id}, venue payout={}",
                    pending.payout
                ),
            }

            false
        });
    }

    fn replay_collected(&mut self, epoch: u64) {
        let Ok((generation, evidence)) = self.evidence_rx.try_recv() else {
            return;
        };

        let Some(collected) = evidence else {
            self.requested = false;
            return;
        };

        if generation != epoch {
            return;
        }

        let id = collected.close.instrument_id;
        if self.pending.contains_key(&id) {
            return;
        }

        match collected.replay(&self.core, &self.dispatch, &self.emitter) {
            Ok(Some(pending)) => {
                self.pending.insert(id, (epoch, pending));
            }
            Ok(None) => {}
            Err(e) => log::warn!("Could not reconcile Lighter settlement for {id}: {e:#}"),
        }
    }

    fn markets(&self, now: UnixNanos) -> Vec<i64> {
        let cache = self.core.cache();

        let (mut active, receipts): (AHashSet<_>, Vec<_>) = {
            let barrier = self.barrier.lock();
            let receipts = barrier.receipt_markets().collect();
            (barrier.pending_instruments().collect(), receipts)
        };

        let positions = cache.positions_open_refs(
            Some(&self.core.venue),
            None,
            None,
            Some(&self.core.account_id),
            None,
        );
        let orders = cache.orders_open_refs(
            Some(&self.core.venue),
            None,
            None,
            Some(&self.core.account_id),
            None,
        );
        active.extend(
            positions
                .iter()
                .map(|position| position.instrument_id)
                .chain(orders.iter().map(|order| order.instrument_id()))
                .filter(|id| {
                    is_binary_option_in_payout(
                        &self.state,
                        &self.dispatch,
                        &self.registry,
                        *id,
                        now,
                    ) || matches!(
                        cache.instrument(id),
                        Some(InstrumentAny::BinaryOption(option))
                            if option.expiration_ns > UnixNanos::default()
                                && option.expiration_ns <= now
                    )
                }),
        );

        let barrier = self.barrier.lock();
        let needs_reconciliation = |id: InstrumentId| {
            barrier.needs_reconciliation(id)
                && !self.pending.contains_key(&id)
                && cache.instrument_close(&id).is_none()
        };

        active
            .iter()
            .copied()
            .filter(|id| needs_reconciliation(*id))
            .filter_map(|id| {
                self.registry
                    .market_index(&id)
                    .or_else(|| binary_option_market_id_from_instrument_id(&id))
            })
            .chain(receipts.into_iter().filter(|market| {
                self.registry
                    .instrument_id(*market)
                    .is_none_or(|id| !active.contains(&id) && needs_reconciliation(id))
            }))
            .collect()
    }
}

struct SettlementEvidence {
    close: InstrumentClose,
    order_command: GenerateOrderStatusReports,
    orders: OrderReportSweep,
    fills: Vec<FillReport>,
    history_complete: bool,
    cap: Decimal,
    receipt_revision: u64,
    receipts: Vec<LighterTrade>,
}

async fn collect_settlements(
    client: LighterReportClient,
    account_index: i64,
    clock: &'static AtomicTime,
    worker_epoch: Arc<AtomicU64>,
    mut request_rx: tokio::sync::mpsc::Receiver<Vec<i64>>,
    evidence_tx: tokio::sync::mpsc::Sender<(u64, Option<SettlementEvidence>)>,
) {
    while let Some(markets) = request_rx.recv().await {
        let generation = worker_epoch.load(Ordering::Acquire);
        let mut queued = markets.into_iter();
        let mut attempted = AHashSet::new();

        while worker_epoch.load(Ordering::Acquire) == generation {
            let Some(market) = next_settlement_market(
                &client.dispatch.bo_settlement.lock(),
                &client.registry,
                &mut queued,
                &attempted,
            ) else {
                break;
            };

            attempted.insert(market);

            let collected =
                match collect_settlement(&client, market, account_index, clock.get_time_ns()).await
                {
                    Ok(collected) => collected,
                    Err(e) => {
                        log::warn!(
                            "Lighter settlement reconciliation failed: {}",
                            scrub_auth(&format!("{e:#}"))
                        );
                        None
                    }
                };

            if let Some(collected) = collected
                && evidence_tx
                    .send((generation, Some(collected)))
                    .await
                    .is_err()
            {
                return;
            }
        }

        if evidence_tx.send((generation, None)).await.is_err() {
            break;
        }
    }
}

fn next_settlement_market(
    barrier: &BinaryOptionCloseBarrier,
    registry: &MarketRegistry,
    queued: &mut impl Iterator<Item = i64>,
    attempted: &AHashSet<i64>,
) -> Option<i64> {
    barrier
        .pending_instruments()
        .filter_map(|id| {
            registry
                .market_index(&id)
                .or_else(|| binary_option_market_id_from_instrument_id(&id))
        })
        .find(|market| !attempted.contains(market))
        .or_else(|| queued.find(|market| !attempted.contains(market)))
}

async fn collect_settlement(
    client: &LighterReportClient,
    market_id: i64,
    account_index: i64,
    now: UnixNanos,
) -> anyhow::Result<Option<SettlementEvidence>> {
    let registered = client.registry.instrument_id(market_id);
    let config = LighterBinaryOptionsConfig::for_recovery_market_ids(&[market_id])
        .context("invalid Lighter settlement market ID")?;
    let events = client
        .http_client
        .fetch_binary_option_events(&config)
        .await?;
    let definitions = client
        .http_client
        .parse_binary_option_events_with_lifecycle_at(&events, Some(&config), false, now)?;

    let Some((instrument, lifecycle)) = definitions.into_iter().find(|(definition, lifecycle)| {
        lifecycle.market_id == market_id && registered.is_none_or(|id| definition.id() == id)
    }) else {
        return Ok(None);
    };

    let Some(ticks) = lifecycle.settlement_price_ticks.filter(|ticks| {
        lifecycle.status == LighterMarketStatus::Settled
            && (0..=lifecycle.settlement_cap).contains(ticks)
    }) else {
        return Ok(None);
    };

    let id = instrument.id();
    if registered.is_none() {
        client.publish_recovered_instrument(&instrument);
    }

    let close_price = Price::from_decimal_dp(
        Decimal::new(i64::from(ticks), u32::from(lifecycle.price_decimals)),
        lifecycle.price_decimals,
    )?;

    if !client
        .dispatch
        .bo_settlement
        .lock()
        .check_close_price(id, close_price)?
    {
        return Ok(None);
    }

    let cap = Decimal::new(
        i64::from(lifecycle.settlement_cap),
        u32::from(lifecycle.price_decimals),
    );

    let order_command =
        GenerateOrderStatusReports::new(UUID4::new(), now, false, Some(id), None, None, None, None);
    let mut orders = client.collect_order_status_reports(&order_command).await;
    if let Some(e) = orders.error.take() {
        return Err(e);
    }

    if orders
        .orders
        .iter()
        .any(|(_, order, _)| !order.order_status.is_closed())
    {
        return Ok(None);
    }

    // Trade retention is account-wide. Only an account-wide sweep can prove
    // it reached the start of the market, even when we only need one book.
    let start = instrument
        .activation_ns()
        .filter(|ts| *ts > UnixNanos::default());

    let fill_command = GenerateFillReports::new(
        UUID4::new(),
        now,
        start.is_none().then_some(id),
        None,
        start,
        None,
        None,
        None,
    );

    let mut instruments = AHashMap::from_iter([(id, instrument)]);
    let mut fills = client
        .collect_fill_reports(
            &fill_command,
            &mut instruments,
            &mut BTreeSet::new(),
            Some(&AHashSet::from_iter([id])),
        )
        .await?;

    if !fills.withheld_instruments.is_empty() {
        return Ok(None);
    }

    let history_complete = fills.covers_window
        && start.is_some_and(|start| fills.oldest_served.is_some_and(|oldest| oldest < start));

    let (receipt_revision, receipts) = client
        .dispatch
        .bo_settlement
        .lock()
        .settlement_receipts(market_id)?;
    let ts_event = latest_payout_time(&receipts, account_index)?.unwrap_or(now);
    anyhow::ensure!(
        fills.reports.iter().all(|fill| fill.ts_event <= ts_event),
        "Lighter settlement for {id} precedes a venue fill",
    );
    let mut seen = AHashSet::new();
    fills
        .reports
        .retain(|fill| seen.insert((fill.venue_order_id, fill.trade_id)));
    fills
        .reports
        .sort_unstable_by_key(|fill| fill_order(fill.ts_event, fill.trade_id));

    Ok(Some(SettlementEvidence {
        close: InstrumentClose::new(
            id,
            close_price,
            InstrumentCloseType::ContractExpired,
            ts_event,
            now,
        ),
        order_command,
        orders,
        fills: fills.reports,
        history_complete,
        cap,
        receipt_revision,
        receipts,
    }))
}

fn latest_payout_time(
    receipts: &[LighterTrade],
    account_index: i64,
) -> anyhow::Result<Option<UnixNanos>> {
    let mut last_payout = None;

    for receipt in receipts {
        let pair = (receipt.ask_account_id, receipt.bid_account_id);
        anyhow::ensure!(
            pair == (account_index, SETTLEMENT_ACCOUNT)
                || pair == (SETTLEMENT_ACCOUNT, account_index),
            "invalid Lighter settlement account pair",
        );
        let time = parse_optional_millis_to_nanos(receipt.timestamp)?
            .context("missing Lighter payout time")?;
        last_payout = Some(last_payout.map_or(time, |prior: UnixNanos| prior.max(time)));
    }

    Ok(last_payout)
}

fn settlement_totals(
    receipts: &[LighterTrade],
    exposure: Decimal,
    yes_price: Decimal,
    cap: Decimal,
) -> anyhow::Result<(Decimal, Decimal)> {
    let mut quantity = Decimal::ZERO;
    let mut payout = Decimal::ZERO;
    let cash_tick = Decimal::new(1, SETTLEMENT_CASH_PRECISION);

    let side_price = if exposure < Decimal::ZERO {
        cap - yes_price
    } else {
        yes_price
    };

    for receipt in receipts {
        anyhow::ensure!(
            receipt.price == yes_price
                && receipt.size > Decimal::ZERO
                && receipt.usd_amount >= Decimal::ZERO
                && receipt.usd_amount.round_dp(SETTLEMENT_CASH_PRECISION) == receipt.usd_amount,
            "invalid Lighter settlement price, size, or payout for trade {}",
            receipt.trade_id,
        );

        let expected = receipt
            .size
            .checked_mul(side_price)
            .context("Lighter settlement payout overflow")?;
        anyhow::ensure!(
            (receipt.usd_amount - expected).abs() < cash_tick,
            "Lighter payout {} differs from expected {expected} for trade {}",
            receipt.usd_amount,
            receipt.trade_id,
        );

        quantity = quantity
            .checked_add(receipt.size)
            .context("Lighter settlement quantity overflow")?;
        payout = payout
            .checked_add(receipt.usd_amount)
            .context("Lighter settlement payout overflow")?;
    }

    Ok((quantity, payout))
}

struct PendingSettlement {
    close: InstrumentClose,
    orders: Vec<OrderStatusReport>,
    fills: Vec<FillReport>,
    exposure: Decimal,
    payout: Decimal,
    receipt_revision: u64,
}

impl SettlementEvidence {
    fn replay(
        self,
        core: &ExecutionClientCore,
        dispatch: &WsDispatchState,
        emitter: &ExecutionEventEmitter,
    ) -> anyhow::Result<Option<PendingSettlement>> {
        let id = self.close.instrument_id;

        if !dispatch
            .bo_settlement
            .lock()
            .check_settlement(self.close, self.receipt_revision)?
        {
            return Ok(None);
        }

        let cache = core.cache();
        if cache.instrument_close(&id).is_some()
            || !matches!(cache.instrument(&id), Some(InstrumentAny::BinaryOption(_)))
        {
            return Ok(None);
        }

        let applied = AppliedFills::collect(&cache, id, core.account_id, &self.fills);
        let mut missing_fills = self
            .fills
            .iter()
            .filter(|fill| !applied.contains(fill))
            .peekable();

        if !self.history_complete && missing_fills.peek().is_some() {
            return Ok(None);
        }

        if let Some(first) = missing_fills.peek()
            && !can_append_fills(&cache, id, core.account_id, first, &self.fills, &applied)
        {
            anyhow::bail!("Lighter settlement for {id} requires replay before retained executions");
        }

        let Some(projected) = self.project_exposure(&cache, core.account_id, &applied) else {
            return Ok(None);
        };

        let (paid_quantity, payout) = settlement_totals(
            &self.receipts,
            projected,
            self.close.close_price.as_decimal(),
            self.cap,
        )?;

        if paid_quantity != projected.abs() {
            return Ok(None);
        }

        drop(cache);

        let orders = finish_order_reports(
            core,
            dispatch,
            self.orders,
            &self.order_command,
            Some(&self.fills),
        )?;
        let order_reports: AHashMap<_, _> = orders
            .iter()
            .map(|order| (order.venue_order_id, order))
            .collect();
        let cache = core.cache();
        let missing_fills: Vec<_> = missing_fills.collect();
        anyhow::ensure!(
            missing_fills
                .iter()
                .all(|fill| order_reports.contains_key(&fill.venue_order_id)),
            "missing Lighter venue order evidence for {id}",
        );
        let pending_orders: Vec<_> = orders
            .iter()
            .filter(|order| !order_applied(&cache, order, &applied))
            .collect();
        drop(cache);

        let events = dispatch.order_events.lock();
        if execution_instruments_pending_with_events(core, dispatch, &events).contains(&id)
            || missing_fills.iter().any(|fill| {
                dispatch
                    .trade_source(fill.trade_id)
                    .as_ref()
                    .is_some_and(TradeDedupSource::is_live)
            })
            || unowned_executions_pending(&core.cache(), dispatch, id, core.account_id)
        {
            return Ok(None);
        }

        let mut barrier = dispatch.bo_settlement.lock();
        if !barrier.check_settlement(self.close, self.receipt_revision)? {
            return Ok(None);
        }

        for fill in missing_fills {
            let mut accepted = order_reports[&fill.venue_order_id].clone();
            accepted.order_status = OrderStatus::Accepted;
            accepted.filled_qty = Quantity::zero(accepted.filled_qty.precision);
            accepted.ts_last = accepted.ts_accepted;
            emitter.try_send_execution_report(ExecutionReport::OrderWithFills(
                Box::new(accepted),
                vec![fill.clone()],
            ))?;
        }

        for terminal in pending_orders {
            emitter
                .try_send_execution_report(ExecutionReport::Order(Box::new(terminal.clone())))?;
        }

        Ok(Some(PendingSettlement {
            close: self.close,
            orders,
            fills: self.fills,
            exposure: projected,
            payout,
            receipt_revision: self.receipt_revision,
        }))
    }

    fn project_exposure(
        &self,
        cache: &Cache,
        account_id: AccountId,
        applied: &AppliedFills,
    ) -> Option<Decimal> {
        let id = self.close.instrument_id;

        let mut revisions: AHashMap<_, _> = self
            .orders
            .orders
            .iter()
            .map(|(_, report, _)| {
                let cached = cached_order(cache, report.venue_order_id);

                (
                    report.venue_order_id,
                    (
                        report,
                        cached
                            .as_ref()
                            .map_or(Decimal::ZERO, |order| order.filled_qty().as_decimal()),
                        cached.is_some(),
                    ),
                )
            })
            .collect();

        let mut projected = current_exposure(cache, id, account_id);

        for fill in &self.fills {
            let (_, filled, cached) = revisions.get_mut(&fill.venue_order_id)?;

            let applied = applied.contains(fill);
            let qty = fill.last_qty.as_decimal();
            if !applied || !*cached {
                *filled += qty;
            }

            if !applied {
                projected += if fill.order_side == OrderSide::Buy {
                    qty
                } else {
                    -qty
                };
            }
        }

        let open_orders_covered = cache
            .orders_open_refs(None, Some(&id), None, Some(&account_id), None)
            .iter()
            .all(|order| {
                order
                    .venue_order_id()
                    .is_some_and(|venue_id| revisions.contains_key(&venue_id))
            });

        if !open_orders_covered
            || revisions
                .values()
                .any(|(order, recovered, _)| *recovered != order.filled_qty.as_decimal())
        {
            return None;
        }

        Some(projected)
    }
}

impl PendingSettlement {
    fn is_applied(&self, cache: &Cache, account_id: AccountId) -> bool {
        let id = self.close.instrument_id;
        let applied = AppliedFills::collect(cache, id, account_id, &self.fills);
        self.orders
            .iter()
            .all(|order| order_applied(cache, order, &applied))
            && self.fills.iter().all(|fill| applied.contains(fill))
            && current_exposure(cache, id, account_id) == self.exposure
    }
}

fn cached_order(cache: &Cache, venue_order_id: VenueOrderId) -> Option<OrderRef<'_>> {
    cache
        .client_order_id(&venue_order_id)
        .and_then(|id| cache.order_ref(id))
}

fn unowned_executions_pending(
    cache: &Cache,
    dispatch: &WsDispatchState,
    instrument_id: InstrumentId,
    account_id: AccountId,
) -> bool {
    let trades = dispatch.unowned_live_trades_matching(|trade| {
        trade.fill.instrument_id == instrument_id && trade.fill.account_id == account_id
    });

    let mut fills = trades.iter().map(|(_, trade)| trade.fill.as_ref());
    let applied = AppliedFills::collect(cache, instrument_id, account_id, fills.clone());
    fills.any(|fill| !applied.contains(fill))
}

fn fill_order(ts_event: UnixNanos, trade_id: TradeId) -> (UnixNanos, Option<u128>) {
    (ts_event, trade_id.as_str().parse().ok())
}

fn can_append_fills(
    cache: &Cache,
    instrument_id: InstrumentId,
    account_id: AccountId,
    first_missing: &FillReport,
    fills: &[FillReport],
    applied: &AppliedFills,
) -> bool {
    let first_missing = fill_order(first_missing.ts_event, first_missing.trade_id);
    let later_applied = fills.iter().any(|fill| {
        fill_order(fill.ts_event, fill.trade_id) >= first_missing && applied.contains(fill)
    });

    !later_applied
        && cache
            .positions_refs(None, Some(&instrument_id), None, Some(&account_id), None)
            .iter()
            .all(|position| {
                position
                    .events
                    .iter()
                    .all(|fill| fill_order(fill.ts_event, fill.trade_id) < first_missing)
            })
}

fn order_applied(cache: &Cache, report: &OrderStatusReport, applied: &AppliedFills) -> bool {
    let order = cached_order(cache, report.venue_order_id).or_else(|| {
        report
            .client_order_id
            .and_then(|id| cache.order_ref(&id))
            .filter(|order| order.venue_order_id().is_none() && report.filled_qty.is_zero())
    });

    if let Some(order) = order {
        order.account_id() == Some(report.account_id)
            && order.instrument_id() == report.instrument_id
            && order.is_closed()
            && order.filled_qty() == report.filled_qty
    } else {
        applied
            .quantities
            .get(&report.venue_order_id)
            .copied()
            .unwrap_or_default()
            == report.filled_qty.as_decimal()
    }
}

#[derive(Default)]
struct AppliedFills {
    trades: AHashSet<(VenueOrderId, TradeId)>,
    quantities: AHashMap<VenueOrderId, Decimal>,
}

impl AppliedFills {
    fn collect<'a>(
        cache: &Cache,
        instrument_id: InstrumentId,
        account_id: AccountId,
        fills: impl IntoIterator<Item = &'a FillReport>,
    ) -> Self {
        let mut applied = Self::default();
        let mut missing = AHashMap::new();

        for fill in fills {
            if let Some(order) = cached_order(cache, fill.venue_order_id) {
                if order.account_id() == Some(account_id)
                    && order.instrument_id() == instrument_id
                    && order.trade_ids().contains(&&fill.trade_id)
                {
                    applied.insert(fill);
                }
            } else {
                missing.insert((fill.venue_order_id, fill.trade_id), (fill, Decimal::ZERO));
            }
        }

        if !missing.is_empty() {
            applied.collect_position_fills(cache, instrument_id, account_id, missing);
        }

        applied
    }

    fn collect_position_fills(
        &mut self,
        cache: &Cache,
        instrument_id: InstrumentId,
        account_id: AccountId,
        mut missing: AHashMap<(VenueOrderId, TradeId), (&FillReport, Decimal)>,
    ) {
        let mut seen = AHashSet::new();

        for position in
            cache.positions_refs(None, Some(&instrument_id), None, Some(&account_id), None)
        {
            let replay = position
                .replay_events
                .iter()
                .filter_map(|event| match event {
                    PositionReplayEvent::Filled(fill) => Some(fill),
                    _ => None,
                });

            for event in replay.chain(&position.events) {
                if let Some((_, quantity)) =
                    missing.get_mut(&(event.venue_order_id, event.trade_id))
                    && seen.insert(event.event_id)
                {
                    *quantity += event.last_qty.as_decimal();
                }
            }
        }

        for (fill, quantity) in missing.into_values() {
            if quantity == fill.last_qty.as_decimal() {
                self.insert(fill);
            }
        }
    }

    fn insert(&mut self, fill: &FillReport) {
        if self.trades.insert((fill.venue_order_id, fill.trade_id)) {
            *self.quantities.entry(fill.venue_order_id).or_default() += fill.last_qty.as_decimal();
        }
    }

    fn contains(&self, fill: &FillReport) -> bool {
        self.trades.contains(&(fill.venue_order_id, fill.trade_id))
    }
}

fn current_exposure(cache: &Cache, id: InstrumentId, account_id: AccountId) -> Decimal {
    cache
        .positions_open_refs(None, Some(&id), None, Some(&account_id), None)
        .iter()
        .map(|position| match position.side {
            PositionSide::Long => position.quantity.as_decimal(),
            PositionSide::Short => -position.quantity.as_decimal(),
            PositionSide::Flat => Decimal::ZERO,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use axum::{Json, Router, extract::Query, routing::get};
    use nautilus_common::{clock::VirtualClock, messages::ExecutionEvent};
    use nautilus_execution::engine::{ExecutionEngine, settlement::settle_instrument_close};
    use nautilus_model::{
        accounts::{Account, AccountAny, MarginAccount},
        enums::{AccountType, LiquiditySide, OmsType, OrderType, TimeInForce},
        events::{
            AccountState, OrderEventAny, OrderFilled, OrderRejected, order::spec::OrderFilledSpec,
        },
        identifiers::PositionId,
        instruments::stubs::binary_option,
        orders::{OrderTestBuilder, stubs::TestOrderEventStubs},
        position::Position,
        types::{AccountBalance, Currency, Money},
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use serde_json::{Value, json};

    use super::*;
    use crate::execution::fixtures::{
        TEST_ACCOUNT_INDEX_I64, cache_accepted_order, client_id, create_execution_client,
        create_execution_client_with_cache, create_execution_client_with_config, test_config,
    };

    fn receipt(price: Decimal, quantity: Decimal, payout: Decimal) -> LighterTrade {
        let data: Value = serde_json::from_str(include_str!(
            "../../test_data/http_binary_option_trades.json"
        ))
        .unwrap();
        let mut row = data["trades"][1].clone();
        row["market_id"] = json!(4280);
        row["size"] = json!(quantity.to_string());
        row["price"] = json!(price.to_string());
        row["usd_amount"] = json!(payout.to_string());
        serde_json::from_value(row).unwrap()
    }

    fn cache_reported_cash(cache: &mut Cache, account_id: AccountId, now: UnixNanos) -> Money {
        let total = Money::from("101.000000 USDC");

        let state = AccountState::new(
            account_id,
            AccountType::Margin,
            vec![AccountBalance::new(
                total,
                Money::zero(Currency::USDC()),
                total,
            )],
            Vec::new(),
            true,
            UUID4::new(),
            now,
            now,
            Some(Currency::USDC()),
        );

        cache
            .add_account(AccountAny::Margin(MarginAccount::new(state, false)))
            .unwrap();
        total
    }

    #[rstest]
    #[case::continuous_yes(dec!(0.393), dec!(1.924), dec!(0.756132))]
    #[case::continuous_no(dec!(0.393), dec!(-1.924), dec!(1.167868))]
    #[case::yes_wins(dec!(1.000), dec!(1.924), dec!(1.924000))]
    #[case::no_loses(dec!(1.000), dec!(-1.924), dec!(0.000000))]
    #[case::no_wins(dec!(0.000), dec!(-1.924), dec!(1.924000))]
    #[case::yes_loses(dec!(0.000), dec!(1.924), dec!(0.000000))]
    #[case::void_yes(dec!(0.160), dec!(1.924), dec!(0.307840))]
    #[case::void_no(dec!(0.160), dec!(-1.924), dec!(1.616160))]
    #[case::cash_ticks(dec!(0.393), dec!(1.9241), dec!(0.756171))]
    fn test_lighter_settlement_receipt_payout(
        #[case] price: Decimal,
        #[case] exposure: Decimal,
        #[case] payout: Decimal,
    ) {
        let row = receipt(price, exposure.abs(), payout);
        assert_eq!(
            settlement_totals(std::slice::from_ref(&row), exposure, price, Decimal::ONE).unwrap(),
            (exposure.abs(), payout)
        );

        let mut incorrect = row;
        incorrect.usd_amount += dec!(0.000001);

        let expected = exposure.abs()
            * if exposure < Decimal::ZERO {
                Decimal::ONE - price
            } else {
                price
            };

        if (incorrect.usd_amount - expected).abs() < dec!(0.000001) {
            incorrect.usd_amount += dec!(0.000001);
        }

        assert!(
            settlement_totals(&[incorrect], exposure, price, Decimal::ONE)
                .unwrap_err()
                .to_string()
                .contains("differs from expected"),
        );
    }

    #[rstest]
    fn test_lighter_settlement_receipts_deduplicate_and_reject_conflicts() {
        let dispatch = WsDispatchState::new();
        let first = receipt(dec!(0.393), dec!(1.000), dec!(0.393000));
        let mut second = receipt(dec!(0.393), dec!(0.924), dec!(0.363132));
        second.trade_id += 1;
        second.trade_id_str = Some(second.trade_id.to_string());

        assert!(dispatch.record_binary_option_settlement_receipt(&first));
        assert!(dispatch.record_binary_option_settlement_receipt(&second));
        assert!(!dispatch.record_binary_option_settlement_receipt(&first));
        let (_, receipts) = dispatch
            .bo_settlement
            .lock()
            .settlement_receipts(4280)
            .unwrap();
        assert_eq!(
            settlement_totals(&receipts, dec!(1.924), dec!(0.393), Decimal::ONE).unwrap(),
            (dec!(1.924), dec!(0.756132)),
        );

        let mut conflicting = first;
        conflicting.usd_amount = dec!(0.392000);
        assert!(!dispatch.record_binary_option_settlement_receipt(&conflicting));
        assert_eq!(
            dispatch
                .bo_settlement
                .lock()
                .settlement_receipts(4280)
                .unwrap_err()
                .to_string(),
            "conflicting Lighter settlement receipts for market 4280",
        );
    }

    #[rstest]
    fn test_lighter_settlement_schedules_receipts_for_unknown_markets() {
        let (client, cache, _) = create_execution_client();
        let (request_tx, _) = tokio::sync::mpsc::channel(1);
        let (_, evidence_rx) = tokio::sync::mpsc::channel(1);
        let (data_tx, _data_rx) = tokio::sync::mpsc::unbounded_channel();

        let work = SettlementWork {
            core: client.core.clone(),
            dispatch: client.dispatch.clone(),
            emitter: client.emitter.clone(),
            registry: Arc::clone(&client.registry),
            state: client.binary_option_state.clone(),
            barrier: Arc::clone(&client.dispatch.bo_settlement),
            data_sender: data_tx.into(),
            request_tx,
            evidence_rx,
            requested: false,
            collect_after: UnixNanos::default(),
            pending: AHashMap::new(),
        };

        let row = receipt(dec!(0.393), dec!(1.924), dec!(0.756132));
        assert_eq!(client.registry.instrument_id(row.market_id), None);
        assert!(
            cache
                .borrow()
                .instruments(&client.core.venue, None)
                .is_empty()
        );
        assert!(
            client
                .dispatch
                .record_binary_option_settlement_receipt(&row)
        );
        assert_eq!(work.markets(UnixNanos::default()), [4280]);
    }

    #[rstest]
    fn test_lighter_settlement_prioritizes_a_close_held_during_history_recovery() {
        let registry = MarketRegistry::default();
        let barrier = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();

        let _reg = crate::common::settlement::CloseBarrierRegistration::new(
            sender.clone(),
            AccountId::from("LIGHTER-001"),
            &barrier,
        );

        let close = InstrumentClose::new(
            InstrumentId::from("ETH-4280-BO.LIGHTER"),
            Price::from("0.393"),
            InstrumentCloseType::ContractExpired,
            UnixNanos::default(),
            UnixNanos::default(),
        );

        let mut queued = [11, 12, 4280, 13].into_iter();
        let mut attempted = AHashSet::new();

        let first = next_settlement_market(&barrier.lock(), &registry, &mut queued, &attempted);
        assert_eq!(first, Some(11));
        attempted.insert(11);
        assert!(!crate::common::settlement::publish_instrument_close(&sender, close).unwrap());
        assert_eq!(
            next_settlement_market(&barrier.lock(), &registry, &mut queued, &attempted),
            Some(4280)
        );
        attempted.insert(4280);
        assert_eq!(
            next_settlement_market(&barrier.lock(), &registry, &mut queued, &attempted),
            Some(12)
        );
        assert_eq!(
            next_settlement_market(&barrier.lock(), &registry, &mut queued, &attempted),
            Some(13)
        );
    }

    #[rstest]
    fn test_lighter_settlement_counts_purged_fills_from_both_netting_cycles() {
        let (client, cache, _) = create_execution_client();
        let account_id = client.core.account_id;
        let id = InstrumentId::from("ETH-4280-BO.LIGHTER");
        let mut instrument = binary_option();
        instrument.id = id;
        let instrument = InstrumentAny::BinaryOption(instrument);
        let position_id = PositionId::new("NETTING-4280");
        let opening = OrderFilledSpec::builder()
            .instrument_id(id)
            .account_id(account_id)
            .position_id(position_id)
            .venue_order_id(VenueOrderId::new("101"))
            .trade_id(TradeId::new("10"))
            .order_side(OrderSide::Buy)
            .last_qty(Quantity::from("1"))
            .last_px(Price::from("0.520"))
            .build();
        let mut buy = Position::new(&instrument, opening.clone());

        let sell = OrderFilled {
            venue_order_id: VenueOrderId::new("102"),
            trade_id: TradeId::new("11"),
            order_side: OrderSide::Sell,
            last_qty: Quantity::from("2"),
            event_id: UUID4::new(),
            ts_event: UnixNanos::from(1_000_000_000),
            ..opening
        };

        let (closing, new_opening) = sell
            .split_for_position_flip(buy.quantity, Some(position_id), UUID4::new())
            .unwrap();
        buy.apply(&closing);
        let mut short = Position::new(&instrument, new_opening);
        short.transfer_replay_state_from(&mut buy);
        cache
            .borrow_mut()
            .add_position(&short, OmsType::Netting)
            .unwrap();

        let report = FillReport::new(
            account_id,
            id,
            sell.venue_order_id,
            sell.trade_id,
            sell.order_side,
            sell.last_qty,
            sell.last_px,
            Money::zero(Currency::USDC()),
            LiquiditySide::Maker,
            None,
            None,
            sell.ts_event,
            sell.ts_init,
            None,
        );

        let cache = cache.borrow();
        assert!(cache.client_order_id(&report.venue_order_id).is_none());
        assert_eq!(short.events.len(), 1);
        assert_eq!(short.events[0].last_qty, Quantity::from("1"));
        let applied = AppliedFills::collect(&cache, id, account_id, std::slice::from_ref(&report));
        assert!(applied.contains(&report));
        assert_eq!(applied.quantities[&report.venue_order_id], dec!(2));
        assert_eq!(current_exposure(&cache, id, account_id), dec!(-1));
    }

    #[rstest]
    fn test_lighter_rejected_order_without_a_venue_binding_is_applied() {
        let (client, cache, _) = create_execution_client();
        let account_id = client.core.account_id;
        let id = InstrumentId::from("ETH-4280-BO.LIGHTER");
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.924"))
            .price(Price::from("0.520"))
            .build();
        let cloid = order.client_order_id();
        let submitted = TestOrderEventStubs::submitted(&order, account_id);

        let rejected = OrderRejected::new(
            order.trader_id(),
            order.strategy_id(),
            id,
            cloid,
            account_id,
            "POST_ONLY".into(),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            true,
        );

        cache
            .borrow_mut()
            .add_order(order, None, Some(client_id()), false)
            .unwrap();
        cache.borrow_mut().update_order(&submitted).unwrap();
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Rejected(rejected))
            .unwrap();

        let venue_id = VenueOrderId::new("353814045725294654");

        let mut report = OrderStatusReport::new(
            account_id,
            id,
            Some(cloid),
            venue_id,
            Some(OrderSide::Buy),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Rejected,
            Quantity::from("1.924"),
            Quantity::from("0.000"),
            UnixNanos::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        );

        let cache = cache.borrow();
        assert_eq!(cache.client_order_id(&venue_id), None);
        assert!(order_applied(&cache, &report, &AppliedFills::default()));

        report.filled_qty = Quantity::from("0.001");
        assert!(!order_applied(&cache, &report, &AppliedFills::default()));
    }

    #[rstest]
    fn test_lighter_settlement_restart_finishes_a_cached_close() {
        let (client, cache, _) = create_execution_client();
        let id = InstrumentId::from("ETH-4280-BO.LIGHTER");
        let mut instrument = binary_option();
        instrument.id = id;
        let expiry = instrument.expiration_ns;
        let instrument = InstrumentAny::BinaryOption(instrument);
        let account_id = client.core.account_id;
        let position_id = PositionId::new("RESTART-4280");
        let opening = OrderFilledSpec::builder()
            .instrument_id(id)
            .account_id(account_id)
            .position_id(position_id)
            .order_side(OrderSide::Buy)
            .last_qty(Quantity::from("1.00"))
            .last_px(Price::from("0.520"))
            .build();
        let position = Position::new(&instrument, opening);

        let close = InstrumentClose::new(
            id,
            Price::from("0.393"),
            InstrumentCloseType::ContractExpired,
            expiry,
            expiry,
        );

        let balance = {
            let mut cache = cache.borrow_mut();
            cache.add_instrument(instrument).unwrap();
            cache
                .add_position_without_order(&position, OmsType::Netting)
                .unwrap();
            cache.add_instrument_close(close).unwrap();
            cache_reported_cash(&mut cache, account_id, expiry)
        };

        let restarted = create_execution_client_with_cache(cache.clone());
        let (request_tx, _request_rx) = tokio::sync::mpsc::channel(1);
        let (_evidence_tx, evidence_rx) = tokio::sync::mpsc::channel(1);
        let (data_tx, mut data_rx) = tokio::sync::mpsc::unbounded_channel();

        let mut work = SettlementWork {
            core: restarted.core.clone(),
            dispatch: restarted.dispatch.clone(),
            emitter: restarted.emitter.clone(),
            registry: Arc::clone(&restarted.registry),
            state: restarted.binary_option_state.clone(),
            barrier: Arc::clone(&restarted.dispatch.bo_settlement),
            data_sender: data_tx.into(),
            request_tx,
            evidence_rx,
            requested: false,
            collect_after: UnixNanos::default(),
            pending: AHashMap::new(),
        };

        let _registration = crate::common::settlement::CloseBarrierRegistration::new(
            work.data_sender.clone(),
            account_id,
            &work.barrier,
        );

        work.tick(0, expiry);

        while let Ok(event) = data_rx.try_recv() {
            let DataEvent::Data(Data::InstrumentClose(recovered)) = event else {
                panic!("expected an instrument close during recovery");
            };

            assert_eq!(recovered, close);
            settle_instrument_close(&mut cache.borrow_mut(), recovered).unwrap();
        }

        work.tick(0, expiry.saturating_add(SETTLEMENT_REST_INTERVAL));

        let cache = cache.borrow();
        let settled = cache.position(&position_id).unwrap();
        assert!(
            settled.is_settled(),
            "the cached close must settle the remaining position on restart"
        );
        assert_eq!(settled.quantity, Quantity::from("0.00"));
        assert_eq!(settled.ts_closed, Some(close.ts_event));
        assert_eq!(settled.realized_pnl, Some(Money::from("-0.127000 USDC")));
        assert_eq!(cache.instrument_close(&id), Some(&close));
        assert_eq!(
            cache
                .account(&account_id)
                .unwrap()
                .balance_total(Some(Currency::USDC())),
            Some(balance)
        );
        assert!(data_rx.try_recv().is_err());
    }

    #[rstest]
    #[case::complete(true)]
    #[case::truncated(false)]
    #[tokio::test]
    async fn test_lighter_settlement_requires_history_before_replaying_payout(
        #[case] complete: bool,
    ) {
        let mut events: Value = serde_json::from_str(include_str!(
            "../../test_data/http_binary_option_events.json"
        ))
        .unwrap();
        let event = &events["events"][0];
        let book = &event["order_books"][0];
        let market_id = book["market_id"].as_i64().unwrap();
        let start = book["start_timestamp"].as_i64().unwrap();
        let payout_time = book["end_timestamp"].as_i64().unwrap() + 1_000;
        let now = UnixNanos::from_millis(u64::try_from(payout_time).unwrap());
        let mut event = event.clone();
        event["order_books"] = json!([book]);
        events["events"] = json!([event]);

        let trade_fixture: Value = serde_json::from_str(include_str!(
            "../../test_data/http_binary_option_trades.json"
        ))
        .unwrap();
        let order_fixture: Value =
            serde_json::from_str(include_str!("../../test_data/http_orders.json")).unwrap();
        let mut orders = Vec::new();
        let mut trades = Vec::new();

        for (id, sell, price, ts) in [
            (101, false, "0.200", start + 1_000),
            (102, true, "0.400", start + 2_000),
            (103, false, "0.600", start + 3_000),
        ]
        .into_iter()
        .filter(|(id, _, _, _)| complete || *id == 103)
        {
            let mut order = order_fixture["orders"][0].clone();
            order["order_index"] = json!(id);
            order["order_id"] = json!(id.to_string());
            order["client_order_index"] = json!(0);
            order["client_order_id"] = json!("0");
            order["market_index"] = json!(market_id);
            order["market_kind"] = json!("bo");
            order["owner_account_index"] = json!(TEST_ACCOUNT_INDEX_I64);
            order["initial_base_amount"] = json!("1.000");
            order["remaining_base_amount"] = json!("0.000");
            order["filled_base_amount"] = json!("1.000");
            order["filled_quote_amount"] = json!(price);
            order["price"] = json!(price);
            order["is_ask"] = json!(sell);
            order["side"] = json!(if sell { "sell" } else { "buy" });
            order["status"] = json!("filled");
            order["timestamp"] = json!(ts);
            order["created_at"] = json!(ts);
            order["updated_at"] = json!(ts);
            orders.push(order);

            let mut trade = trade_fixture["trades"][0].clone();
            trade["trade_id"] = json!(id);
            trade["trade_id_str"] = json!(id.to_string());
            trade["market_id"] = json!(market_id);
            trade["market_symbol"] = json!("EXAMPLE-A");
            trade["timestamp"] = json!(ts);
            trade["size"] = json!("1.000");
            trade["price"] = json!(price);
            trade["usd_amount"] = json!(price);
            trade["is_maker_ask"] = json!(sell);
            trade["taker_fee"] = json!(0);
            trade["maker_position_size_before"] = json!(if sell { "1.000" } else { "0.000" });
            trade["ask_account_id"] = json!(if sell { TEST_ACCOUNT_INDEX_I64 } else { 20 });
            trade["bid_account_id"] = json!(if sell { 20 } else { TEST_ACCOUNT_INDEX_I64 });
            trade["ask_client_id_str"] = json!("0");
            trade["bid_client_id_str"] = json!("0");
            trade[if sell { "ask_id" } else { "bid_id" }] = json!(id);
            trade[if sell { "ask_id_str" } else { "bid_id_str" }] = json!(id.to_string());
            trades.push(trade);
        }

        let mut payout = trade_fixture["trades"][1].clone();
        payout["market_id"] = json!(market_id);
        payout["market_symbol"] = json!("EXAMPLE-A");
        payout["timestamp"] = json!(payout_time);
        payout["size"] = json!("1.000");
        payout["usd_amount"] = json!("1.000000");
        payout["ask_account_id"] = json!(SETTLEMENT_ACCOUNT);
        payout["bid_account_id"] = json!(TEST_ACCOUNT_INDEX_I64);
        trades.push(payout);
        trades.reverse();

        let mut before_market = trade_fixture["trades"][0].clone();
        before_market["market_id"] = json!(0);
        before_market["market_kind"] = Value::Null;
        before_market["timestamp"] = json!(start - 1_000);

        let app = Router::new()
            .route("/api/v1/events", get(move || async move { Json(events) }))
            .route(
                "/api/v1/accountActiveOrders",
                get(|| async { Json(json!({"code": 200, "orders": []})) }),
            )
            .route(
                "/api/v1/accountInactiveOrders",
                get(move || async move { Json(json!({"code": 200, "orders": orders})) }),
            )
            .route(
                "/api/v1/trades",
                get(
                    move |Query(query): Query<AHashMap<String, String>>| async move {
                        let mut trades = trades;
                        if complete && !query.contains_key("market_id") {
                            trades.push(before_market);
                        }

                        Json(json!({"code": 200, "trades": trades}))
                    },
                ),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (client, cache, mut execution_rx) =
            create_execution_client_with_config(crate::config::LighterExecutionClientConfig {
                base_url_http: Some(format!("http://{addr}")),
                binary_options: Some(LighterBinaryOptionsConfig::default()),
                ..test_config()
            });

        let evidence = collect_settlement(
            &client.order_report_client(),
            market_id,
            TEST_ACCOUNT_INDEX_I64,
            now,
        )
        .await
        .unwrap();
        server.abort();

        let Some(evidence) = evidence else {
            assert!(
                !complete,
                "complete venue history should yield settlement evidence"
            );
            assert!(execution_rx.try_recv().is_err());
            return;
        };

        let expected_trade_ids = if complete {
            &["101", "102", "103"][..]
        } else {
            &["103"][..]
        };

        assert_eq!(
            evidence
                .fills
                .iter()
                .map(|fill| fill.trade_id.as_str())
                .collect::<Vec<_>>(),
            expected_trade_ids,
        );
        let id = evidence.close.instrument_id;
        assert_eq!(id, InstrumentId::from("EXAMPLE-A-4331-BO.LIGHTER"));
        let instrument = crate::websocket::dispatch::LIGHTER_INSTRUMENT_CACHE
            .get(&id)
            .unwrap()
            .value()
            .clone();

        let balance = {
            let mut cache = cache.borrow_mut();
            cache.add_instrument(instrument).unwrap();
            cache_reported_cash(&mut cache, client.core.account_id, now)
        };

        let pending = evidence
            .replay(&client.core, &client.dispatch, &client.emitter)
            .unwrap();

        if !complete {
            assert!(
                execution_rx.try_recv().is_err(),
                "truncated history must not replay any fills"
            );
            assert!(
                pending.is_none(),
                "matching exposure and payout cannot prove the missing execution cycle"
            );
            return;
        }

        let pending = pending.expect("replay complete history");

        let mut engine = ExecutionEngine::new(
            Rc::new(RefCell::new(VirtualClock::new())),
            cache.clone(),
            None,
        );

        while let Ok(event) = execution_rx.try_recv() {
            if let ExecutionEvent::Report(report) = event {
                engine.reconcile_execution_report(&report);
            }
        }

        assert!(pending.is_applied(&cache.borrow(), client.core.account_id));
        assert_eq!(pending.payout, Decimal::ONE);
        let settled = settle_instrument_close(&mut cache.borrow_mut(), pending.close).unwrap();
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].1, Quantity::from("1.000"));
        assert_eq!(
            settled[0].0.realized_pnl,
            Some(Money::from("0.400000 USDC"))
        );
        assert_eq!(
            cache
                .borrow()
                .account(&client.core.account_id)
                .unwrap()
                .balance_total(Some(Currency::USDC())),
            Some(balance)
        );
    }

    #[rstest]
    #[case::yes(OrderSide::Buy, dec!(0.756132), dec!(-0.244348))]
    #[case::no(OrderSide::Sell, dec!(1.167868), dec!(0.244348))]
    fn test_lighter_settlement_waits_for_final_fill_and_closes_once(
        #[case] side: OrderSide,
        #[case] payout: Decimal,
        #[case] realized_pnl: Decimal,
    ) {
        let (client, cache, mut events) = create_execution_client();
        let account_id = client.core.account_id;
        let instrument_id = InstrumentId::from("ETH-4280-BO.LIGHTER");
        let mut instrument = binary_option();
        instrument.id = instrument_id;
        instrument.size_precision = 3;
        instrument.size_increment = Quantity::from("0.001");
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::BinaryOption(instrument))
            .unwrap();

        let execution_time = UnixNanos::from(1_000_000_000);
        let payout_time = UnixNanos::from(2_000_000_000);
        let account_balance = dec!(100) + payout;

        let balance = AccountBalance::new(
            Money::from_decimal(account_balance, Currency::USDC()).unwrap(),
            Money::zero(Currency::USDC()),
            Money::from_decimal(account_balance, Currency::USDC()).unwrap(),
        );

        let state = AccountState::new(
            account_id,
            AccountType::Margin,
            vec![balance],
            Vec::new(),
            true,
            UUID4::new(),
            payout_time,
            payout_time,
            Some(Currency::USDC()),
        );

        cache
            .borrow_mut()
            .add_account(AccountAny::Margin(MarginAccount::new(state, false)))
            .unwrap();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .side(side)
            .quantity(Quantity::from("2.000"))
            .price(Price::from("0.520"))
            .build();
        let venue_order_id = VenueOrderId::new("353814045725294656");
        let (_, client_order_id) =
            cache_accepted_order(&cache, order, venue_order_id, Some(client_id()));

        let fill = FillReport::new(
            account_id,
            instrument_id,
            venue_order_id,
            TradeId::new("1000034468"),
            side,
            Quantity::from("1.924"),
            Price::from("0.520"),
            Money::zero(Currency::USDC()),
            LiquiditySide::Maker,
            Some(client_order_id),
            None,
            execution_time,
            payout_time,
            None,
        );

        let mut terminal = OrderStatusReport::new(
            account_id,
            instrument_id,
            Some(client_order_id),
            venue_order_id,
            Some(side),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Canceled,
            Quantity::from("2.000"),
            Quantity::from("1.924"),
            UnixNanos::default(),
            payout_time,
            payout_time,
            None,
        );

        terminal.price = Some(Price::from("0.520"));

        let filtered_zero_fill = OrderStatusReport {
            client_order_id: None,
            venue_order_id: VenueOrderId::new("353814045725294655"),
            filled_qty: Quantity::from("0.000"),
            ..terminal.clone()
        };

        let close = InstrumentClose::new(
            instrument_id,
            Price::from("0.393"),
            InstrumentCloseType::ContractExpired,
            payout_time,
            payout_time,
        );

        let order_command = GenerateOrderStatusReports::new(
            UUID4::new(),
            payout_time,
            false,
            Some(instrument_id),
            None,
            None,
            None,
            None,
        );

        let evidence = || SettlementEvidence {
            close,
            order_command: order_command.clone(),
            orders: OrderReportSweep {
                orders: vec![
                    (123, terminal.clone(), None),
                    (124, filtered_zero_fill.clone(), None),
                ],
                ..OrderReportSweep::default()
            },
            fills: vec![fill.clone()],
            history_complete: true,
            cap: Decimal::ONE,
            receipt_revision: 0,
            receipts: vec![receipt(dec!(0.393), dec!(1.924), payout)],
        };

        let conflicted = WsDispatchState::new();
        let mut changed = receipt(dec!(0.393), dec!(1.924), payout);
        assert!(conflicted.record_binary_option_settlement_receipt(&changed));
        let mut stale_evidence = evidence();
        stale_evidence.receipt_revision = conflicted
            .bo_settlement
            .lock()
            .settlement_receipts(4280)
            .unwrap()
            .0;
        changed.usd_amount += dec!(0.000001);
        assert!(!conflicted.record_binary_option_settlement_receipt(&changed));
        assert!(
            stale_evidence
                .replay(&client.core, &conflicted, &client.emitter)
                .unwrap()
                .is_none()
        );
        assert!(events.try_recv().is_err());

        let live = WsDispatchState::new();
        assert!(live.mark_trade_seen(fill.trade_id));
        assert!(
            evidence()
                .replay(&client.core, &live, &client.emitter)
                .unwrap()
                .is_none()
        );
        assert!(events.try_recv().is_err());

        let unowned = WsDispatchState::new();

        let queued_fill = FillReport {
            trade_id: TradeId::new("1000034470"),
            venue_order_id: VenueOrderId::new("353814045725294660"),
            client_order_id: None,
            ..fill.clone()
        };

        let (shared_tx, mut shared_rx) = tokio::sync::mpsc::unbounded_channel();
        let shared_sender: EventSender<DataEvent> = shared_tx.into();
        let other = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));

        let _first = crate::common::settlement::CloseBarrierRegistration::new(
            shared_sender.clone(),
            account_id,
            &unowned.bo_settlement,
        );

        let _second = crate::common::settlement::CloseBarrierRegistration::new(
            shared_sender.clone(),
            AccountId::from("LIGHTER-002"),
            &other,
        );

        assert!(
            !authorize_and_publish_close(&shared_sender, &unowned.bo_settlement, close, 0, 0)
                .unwrap()
        );
        super::super::stream::publish_unowned_fill(&queued_fill, None, &unowned, &client.emitter)
            .unwrap();
        assert!(
            unowned
                .bo_settlement
                .lock()
                .needs_reconciliation(instrument_id)
        );
        assert!(!authorize_and_publish_close(&shared_sender, &other, close, 0, 0).unwrap());
        assert!(shared_rx.try_recv().is_err());
        assert!(
            evidence()
                .replay(&client.core, &unowned, &client.emitter)
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            events.try_recv().unwrap(),
            ExecutionEvent::Report(ExecutionReport::Fill(queued))
                if *queued == queued_fill
        ));
        assert!(events.try_recv().is_err());

        let pending = evidence()
            .replay(&client.core, &client.dispatch, &client.emitter)
            .unwrap()
            .expect("complete venue order and fill evidence");
        assert!(!pending.is_applied(&cache.borrow(), account_id));

        let ExecutionEvent::Report(first) = events.try_recv().unwrap() else {
            panic!("expected a reconciliation event for the final fill");
        };

        engine.reconcile_execution_report(&first);
        assert!(!pending.is_applied(&cache.borrow(), account_id));

        let (request_tx, _) = tokio::sync::mpsc::channel(1);
        let (_, evidence_rx) = tokio::sync::mpsc::channel(1);
        let (data_tx, mut data_rx) = tokio::sync::mpsc::unbounded_channel();

        let mut work = SettlementWork {
            core: client.core.clone(),
            dispatch: client.dispatch.clone(),
            emitter: client.emitter.clone(),
            registry: Arc::clone(&client.registry),
            state: client.binary_option_state.clone(),
            barrier: Arc::clone(&client.dispatch.bo_settlement),
            data_sender: data_tx.into(),
            request_tx,
            evidence_rx,
            requested: false,
            collect_after: payout_time.saturating_add(SETTLEMENT_REST_INTERVAL),
            pending: AHashMap::from_iter([(instrument_id, (0, pending))]),
        };

        work.publish_ready(0, payout_time);
        assert!(work.pending.contains_key(&instrument_id));
        assert!(data_rx.try_recv().is_err());

        let ExecutionEvent::Report(second) = events.try_recv().unwrap() else {
            panic!("expected terminal order reconciliation");
        };

        engine.reconcile_execution_report(&second);
        assert!(
            work.pending[&instrument_id]
                .1
                .is_applied(&cache.borrow(), account_id)
        );
        assert_eq!(work.pending[&instrument_id].1.payout, payout);
        work.dispatch = unowned;
        work.publish_ready(0, payout_time);
        assert!(work.pending.contains_key(&instrument_id));
        assert!(data_rx.try_recv().is_err());

        work.dispatch = client.dispatch.clone();
        work.publish_ready(0, payout_time);
        assert!(work.pending.is_empty());
        assert!(matches!(data_rx.try_recv().unwrap(),
            DataEvent::Data(Data::InstrumentClose(actual)) if actual == close
        ));

        let mut historical = evidence();
        historical.fills.insert(
            0,
            FillReport {
                trade_id: TradeId::new("1000034467"),
                ts_event: execution_time,
                ..fill.clone()
            },
        );

        assert_eq!(
            historical
                .replay(&client.core, &client.dispatch, &client.emitter)
                .err()
                .unwrap()
                .to_string(),
            format!(
                "Lighter settlement for {instrument_id} requires replay before retained executions"
            ),
        );
        assert!(events.try_recv().is_err());

        cache
            .borrow_mut()
            .purge_order(client_order_id, false)
            .unwrap();
        assert!(cache.borrow().client_order_id(&venue_order_id).is_none());
        client.dispatch.mark_unowned_trade_seen(&fill, None, None);
        assert!(!unowned_executions_pending(
            &cache.borrow(),
            &client.dispatch,
            instrument_id,
            account_id,
        ));

        let recovered = evidence()
            .replay(&client.core, &client.dispatch, &client.emitter)
            .unwrap()
            .expect("the cached position retains the final fill");
        assert!(recovered.is_applied(&cache.borrow(), account_id));
        assert!(events.try_recv().is_err());

        let settled = settle_instrument_close(&mut cache.borrow_mut(), close).unwrap();
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].1, Quantity::from("1.924"));
        assert_eq!(
            settled[0].0.realized_pnl.unwrap().as_decimal(),
            realized_pnl
        );
        assert_eq!(settled[0].0.side, PositionSide::Flat);
        assert_eq!(
            cache.borrow().instrument_close(&instrument_id),
            Some(&close)
        );
        let duplicate = settle_instrument_close(&mut cache.borrow_mut(), close).unwrap();
        assert!(duplicate.is_empty());

        let restarted = create_execution_client_with_cache(cache.clone());
        assert!(
            evidence()
                .replay(&restarted.core, &restarted.dispatch, &restarted.emitter)
                .unwrap()
                .is_none()
        );

        let engine = Rc::new(RefCell::new(engine));
        ExecutionEngine::subscribe_venue_instrument_closes(&engine, instrument_id.venue);
        let late_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id("LATE-4280".into())
            .side(side)
            .quantity(Quantity::from("1.924"))
            .price(Price::from("0.520"))
            .build();
        let late_venue_id = VenueOrderId::from("353814045725294657");
        let (_, late_client_id) =
            cache_accepted_order(&cache, late_order, late_venue_id, Some(client_id()));

        let late_fill = FillReport {
            trade_id: TradeId::new("1000034469"),
            venue_order_id: late_venue_id,
            client_order_id: Some(late_client_id),
            ..fill
        };

        engine
            .borrow_mut()
            .reconcile_execution_report(&ExecutionReport::Fill(Box::new(late_fill)));

        let cache = cache.borrow();
        assert_eq!(
            cache.order(&late_client_id).unwrap().status(),
            OrderStatus::Filled
        );
        assert!(
            cache
                .positions_open_refs(None, Some(&instrument_id), None, Some(&account_id), None)
                .is_empty()
        );
        assert_eq!(
            cache
                .account(&account_id)
                .unwrap()
                .balance_total(Some(Currency::USDC()))
                .unwrap()
                .as_decimal(),
            account_balance,
        );
    }
}
