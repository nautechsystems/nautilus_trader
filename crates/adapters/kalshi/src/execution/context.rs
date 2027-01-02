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
    cmp::Ordering,
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering as AtomicOrdering},
    },
};

use anyhow::Context;
use nautilus_common::{
    cache::{Cache, fifo::FifoCache},
    messages::ExecutionReport,
};
use nautilus_core::{Params, UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_live::{ExecutionEventEmitter, execution::context::OrderContext};
use nautilus_model::{
    enums::{AccountType, OrderSide, OrderStatus, OrderType, PositionSide, TimeInForce},
    events::{
        AccountState, OrderAccepted, OrderCanceled, OrderDenied, OrderEventAny, OrderFilled,
        OrderRejected, OrderSubmitted, OrderUpdated,
    },
    identifiers::{AccountId, ClientOrderId, InstrumentId, StrategyId, TradeId, VenueOrderId},
    instruments::BinaryOption,
    orders::{LimitOrder, Order, OrderAny},
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::{Currency, Price, Quantity},
};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{
    KalshiExecutionSnapshot,
    account::{self, AccountLedger},
    mutation::{Command, PendingMutation},
    reports,
    settlement::SettlementBarrier,
    snapshot::RecoverySource,
    stream::PrivateReceivers,
    submit, timestamp,
};
use crate::{
    common::{
        enums::{OrderType as VenueOrderType, OrderUpdateReason},
        parse::parse_instrument_id,
    },
    http::{
        models::{
            BookSide, Field, Fill, FixedPoint, MarketPosition, Order as VenueOrder,
            OrderStatus as VenueStatus, OutcomeSide, SelfTradePrevention,
        },
        query::{AccountQuery, CreateOrderRequest},
    },
    websocket::messages::KalshiWsMessage,
};

/// Execution state the private stream uses to turn venue evidence into order events.
#[derive(Debug)]
pub struct PrivateState {
    pub(super) ledger: AccountLedger,
    pub(super) barrier: Arc<Mutex<SettlementBarrier>>,
    pub(super) orders: HashMap<ClientOrderId, PrivateOrder>,
    pub(super) session: String,
    pub(super) epoch: Option<(u64, u64)>,
    pub(super) start: UnixNanos,
    pub(super) startup_cash: Option<StartupCash>,
    pub(super) submissions: HashSet<ClientOrderId>,
    pub(super) batches: HashMap<UUID4, Vec<ClientOrderId>>,
    pub(super) batches_blocking_admission: HashSet<ClientOrderId>,
    pub(super) mutations: HashMap<ClientOrderId, PendingMutation>,
    pub(super) mutations_dispatched: HashSet<UUID4>,
    bindings: HashMap<VenueOrderId, ClientOrderId>,
    single_creates: SingleCreates,
    fills: FifoCache<TradeId, 100_000>,
    logged_fill_mismatches: Option<FifoCache<TradeId, 1_000>>,
    pub(super) positions: HashMap<InstrumentId, Decimal>,
    pub(super) external_leaves: HashMap<(InstrumentId, OrderSide), Decimal>,
    positions_ts: HashMap<InstrumentId, UnixNanos>,
    flat_settlements: HashSet<InstrumentId>,
    positions_initialized: bool,
    notices_fills: HashMap<TradeId, FillNotice>,
    covered_fills: HashMap<InstrumentId, UnixNanos>,
    notices_orders: HashMap<VenueOrderId, OrderNotice>,
    pub(super) notices_positions: HashMap<InstrumentId, PositionNotice>,
    notices_sequence: u64,
    notices_start: Option<UnixNanos>,
    pub(super) reports_admitted: bool,
    pub(super) receiver_return: Option<tokio::sync::oneshot::Receiver<PrivateReceivers>>,
    pub(super) recovery_registration: Option<RecoveryRegistration>,
}

#[derive(Debug)]
pub(super) struct RecoveryRegistration {
    pub(super) token: CancellationToken,
    pub(super) retirement_session: String,
}

#[derive(Debug, Default)]
struct SingleCreates {
    pending: HashMap<ClientOrderId, SingleCreateEvidence>,
    // None excludes this venue ID from all pending creates
    venues: HashMap<Arc<str>, Option<ClientOrderId>>,
}

impl SingleCreates {
    fn remove(&mut self, client: &ClientOrderId) {
        if self.pending.remove(client).is_some() && self.pending.is_empty() {
            self.venues.clear();
        }
    }

    fn observe(&mut self, client: Option<ClientOrderId>, venue: &str) {
        if self.pending.is_empty() {
            return;
        }

        if let Some(&prior) = self.venues.get(venue) {
            if prior != client {
                for id in prior.into_iter().chain(client) {
                    self.remove(&id);
                }
            }

            return;
        }

        let venue = Arc::<str>::from(venue);

        if let Some(id) = client
            && let Some(evidence) = self.pending.get_mut(&id)
        {
            if evidence.venue.is_none() {
                evidence.venue = Some(Arc::clone(&venue));
                self.venues.insert(venue, Some(id));
                return;
            }

            self.remove(&id);
        }

        if !self.pending.is_empty() {
            self.venues.insert(venue, None);
        }
    }
}

#[derive(Debug)]
struct SingleCreateEvidence {
    self_trade_prevention_type: SelfTradePrevention,
    cancel_order_on_pause: bool,
    ambiguous: bool,
    venue: Option<Arc<str>>,
}

impl SingleCreateEvidence {
    fn matches_cancellation(&self, order: &OrderAny, row: &VenueOrder) -> bool {
        let expiry_matches = match row.expiration_time {
            Field::Missing => true,
            Field::Null => order.expire_time().is_none(),
            Field::Value(_) => timestamp(&row.expiration_time)
                .is_ok_and(|expiry| Some(expiry) == order.expire_time()),
        };

        row.status == VenueStatus::Canceled
            && row.order_type == VenueOrderType::Limit
            && row.ticker == order.instrument_id().symbol.as_str()
            && reports::direction(row.book_side, row.outcome_side).ok() == Some(order.order_side())
            && row.initial_count_fp.0 == order.quantity().as_decimal()
            && order
                .price()
                .is_some_and(|price| price.as_decimal() == row.yes_price_dollars.0)
            && reports::complementary(row.yes_price_dollars, row.no_price_dollars).is_ok()
            && expiry_matches
            && !matches!(row.self_trade_prevention_type, Field::Value(stp) if stp != self.self_trade_prevention_type)
            && !matches!(row.cancel_order_on_pause, Field::Value(cancel) if cancel != self.cancel_order_on_pause)
            && [
                row.fill_count_fp,
                row.remaining_count_fp,
                row.maker_fill_cost_dollars,
                row.taker_fill_cost_dollars,
                row.maker_fees_dollars,
                row.taker_fees_dollars,
            ]
            .into_iter()
            .all(|amount| amount.0.is_zero())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CrossCandidate {
    pub(super) client: ClientOrderId,
    pub(super) venue: VenueOrderId,
}

const SESSION_INFO_KEY: &str = "kalshi_session";

const EXECUTION_AMOUNTS: [&str; 4] = [
    "maker_fill_cost_dollars",
    "taker_fill_cost_dollars",
    "maker_fees_dollars",
    "taker_fees_dollars",
];

fn existing_client_id(raw: &str) -> Option<ClientOrderId> {
    ustr::Ustr::from_existing(raw).and_then(|id| ClientOrderId::new_checked(id.as_str()).ok())
}

fn cross_expiry_matches(order: &OrderAny, value: &Value) -> bool {
    match (order.time_in_force(), order.expire_time()) {
        (TimeInForce::Gtc, None) => ["expiration_time", "expiration_ts_ms"]
            .into_iter()
            .all(|key| value.get(key).is_none_or(Value::is_null)),
        (TimeInForce::Gtd, Some(expected)) => {
            value
                .get("expiration_ts_ms")
                .is_none_or(|ms| ms.as_u64() == Some(expected.as_millis()))
                && value.get("expiration_time").is_none_or(|expiry| {
                    expiry
                        .as_str()
                        .and_then(|s| s.parse::<jiff::Timestamp>().ok())
                        .is_some_and(|actual| {
                            actual.as_nanosecond() == i128::from(expected.as_u64())
                        })
                })
        }
        _ => false,
    }
}

fn same_unbound_submission(prior: &OrderAny, next: &OrderAny) -> bool {
    next.status() == OrderStatus::Submitted
        && next.venue_order_id().is_none()
        && prior.init_id() == next.init_id()
        && prior.client_order_id() == next.client_order_id()
        && prior.trader_id() == next.trader_id()
        && prior.strategy_id() == next.strategy_id()
        && prior.instrument_id() == next.instrument_id()
        && prior.account_id() == next.account_id()
        && prior.order_type() == next.order_type()
        && prior.order_side() == next.order_side()
        && prior.quantity() == next.quantity()
        && prior.price() == next.price()
        && prior.time_in_force() == next.time_in_force()
        && prior.expire_time() == next.expire_time()
        && prior.is_post_only() == next.is_post_only()
        && prior.is_reduce_only() == next.is_reduce_only()
        && prior.order_list_id() == next.order_list_id()
}

struct RecordedFills<'a> {
    client_order_id: ClientOrderId,
    by_trade: HashMap<TradeId, &'a OrderFilled>,
}

impl<'a> RecordedFills<'a> {
    fn new(
        client_order_id: ClientOrderId,
        events: impl Iterator<Item = &'a OrderEventAny>,
    ) -> Self {
        let mut by_trade = HashMap::new();

        for event in events {
            if let OrderEventAny::Filled(fill) = event {
                by_trade.insert(fill.trade_id, fill);
            }
        }
        Self {
            client_order_id,
            by_trade,
        }
    }

    fn matching(&self, report: &FillReport) -> Option<&'a OrderFilled> {
        let recorded = *self.by_trade.get(&report.trade_id)?;
        (recorded.account_id == report.account_id
            && recorded.instrument_id == report.instrument_id
            && recorded.venue_order_id == report.venue_order_id
            && recorded.client_order_id == self.client_order_id
            && report
                .client_order_id
                .is_none_or(|id| id == self.client_order_id)
            && recorded.order_side == report.order_side)
            .then_some(recorded)
    }
}

pub(super) struct RecoveryFills<'a> {
    reports: &'a [FillReport],
    recorded: RecordedFills<'a>,
}

impl<'a> RecoveryFills<'a> {
    fn new(
        client_order_id: ClientOrderId,
        events: impl Iterator<Item = &'a OrderEventAny>,
        reports: &'a [FillReport],
    ) -> Self {
        let recorded = if reports.is_empty() {
            RecordedFills::new(client_order_id, std::iter::empty())
        } else {
            RecordedFills::new(client_order_id, events)
        };
        Self { reports, recorded }
    }

    pub(super) fn matching(&self, report: &FillReport) -> Option<&'a OrderFilled> {
        self.recorded.matching(report)
    }

    // Accounting for an applied fill keeps the terms its order event recorded
    fn accounting(&self, report: &FillReport) -> FillReport {
        let mut accounting = report.clone();
        if let Some(recorded) = self.matching(report) {
            accounting.last_qty = recorded.last_qty;
            accounting.last_px = recorded.last_px;
            accounting.liquidity_side = recorded.liquidity_side;
            accounting.ts_event = recorded.ts_event;

            if let Some(commission) = recorded.commission {
                accounting.commission = commission;
            }
        }

        accounting
    }
}

#[allow(
    clippy::missing_panics_doc,
    reason = "private state mutex poisoning is not expected"
)]
impl PrivateState {
    /// Creates empty private execution state.
    #[must_use]
    #[allow(
        clippy::new_without_default,
        reason = "construction records a session id and clock time, so Default would not be stable"
    )]
    pub fn new() -> Self {
        Self {
            ledger: AccountLedger::new(),
            barrier: Arc::new(Mutex::new(SettlementBarrier::default())),
            orders: HashMap::new(),
            session: UUID4::new().to_string(),
            epoch: None,
            start: get_atomic_clock_realtime().get_time_ns(),
            startup_cash: None,
            submissions: HashSet::new(),
            batches: HashMap::new(),
            batches_blocking_admission: HashSet::new(),
            mutations: HashMap::new(),
            mutations_dispatched: HashSet::new(),
            bindings: HashMap::new(),
            single_creates: SingleCreates::default(),
            fills: FifoCache::new(),
            logged_fill_mismatches: None,
            positions: HashMap::new(),
            external_leaves: HashMap::new(),
            positions_ts: HashMap::new(),
            flat_settlements: HashSet::new(),
            positions_initialized: false,
            notices_fills: HashMap::new(),
            covered_fills: HashMap::new(),
            notices_orders: HashMap::new(),
            notices_positions: HashMap::new(),
            notices_sequence: 0,
            notices_start: None,
            reports_admitted: false,
            receiver_return: None,
            recovery_registration: None,
        }
    }

    pub(super) fn requires_rebase(&self, order: &OrderAny) -> bool {
        !self.ledger.total_is_unknown()
            && !order.trade_ids().is_empty()
            && !self.orders.contains_key(&order.client_order_id())
    }

    pub(super) fn rebase(&mut self) {
        self.ledger.rebase();
        self.positions_initialized = false;
        self.flat_settlements.clear();
        self.invalidate_coverage();
    }

    /// Records opening position evidence once.
    ///
    /// Later calls keep the first seed until an accounting rebase. Each restored order receives a
    /// zero net when the seed omits its instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if a supplied net overflows.
    pub fn seed_positions(
        &mut self,
        positions: impl IntoIterator<Item = (InstrumentId, Decimal, UnixNanos)>,
    ) -> anyhow::Result<()> {
        if self.positions_initialized {
            return Ok(());
        }

        let mut nets = HashMap::new();
        let mut timestamps = HashMap::new();

        for (id, qty, timestamp) in positions {
            let net: &mut Decimal = nets.entry(id).or_insert(Decimal::ZERO);
            *net = net
                .checked_add(qty)
                .context("cached account net overflow")?;
            timestamps
                .entry(id)
                .and_modify(|ts: &mut UnixNanos| *ts = (*ts).max(timestamp))
                .or_insert(timestamp);
        }

        for id in nets.keys() {
            self.barrier
                .lock()
                .expect("settlement barrier lock")
                .track(*id);
        }

        for context in self.orders.values() {
            nets.entry(context.order.instrument_id())
                .or_insert(Decimal::ZERO);
        }

        self.positions = nets;
        self.positions_ts = timestamps;
        self.positions_initialized = true;
        Ok(())
    }

    /// Inserts or replaces one cached order when the incoming record is not older.
    ///
    /// A new cached order that already has fills rebases private cash when the ledger has a known
    /// total.
    pub fn restore(&mut self, order: OrderAny) {
        if self.requires_rebase(&order) {
            self.rebase();
        }

        let id = order.client_order_id();
        let prior = self.orders.get(&id);
        if prior.is_some_and(|prior| {
            let cached_trades: HashSet<_> = order.trade_ids().into_iter().collect();
            prior.order.ts_last() > order.ts_last()
                || prior.order.venue_order_id().is_some() && order.venue_order_id().is_none()
                || prior.order.is_closed() && !order.is_closed()
                || prior
                    .order
                    .trade_ids()
                    .into_iter()
                    .any(|id| !cached_trades.contains(id))
        }) {
            return;
        }

        let source_ts = prior.map_or(order.ts_last(), |prior| {
            prior.source_ts.max(order.ts_last())
        });

        let mut accounted = prior.map_or_default(|prior| prior.accounted.clone());

        if self.ledger.total_is_unknown() {
            for trade_id in order.trade_ids() {
                self.fills.add(*trade_id);
                accounted.insert(*trade_id);
            }
        }

        self.barrier
            .lock()
            .expect("settlement barrier lock")
            .track(order.instrument_id());
        if prior.is_none() || !order.is_closed() {
            self.start = self.start.min(order.ts_init());
        }

        if prior.is_none_or(|prior| !same_unbound_submission(&prior.order, &order)) {
            self.single_creates.remove(&id);
        }

        self.invalidate_coverage();
        let venue_id = order.venue_order_id();

        let context = PrivateOrder {
            order,
            accounted,
            source_ts,
        };

        if let Some(venue_id) = venue_id {
            self.bind_order(venue_id, id);
        }

        self.orders.insert(id, context);
    }

    pub(super) fn submit(
        &mut self,
        order: &mut OrderAny,
        hold: Decimal,
        position_qty: Option<Decimal>,
        emitter: &ExecutionEventEmitter,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        let id = order.client_order_id();
        anyhow::ensure!(
            !self.orders.contains_key(&id),
            "Kalshi order already tracked"
        );
        self.check_reduction(order, position_qty)?;
        let now = get_atomic_clock_realtime().get_time_ns();

        let submitted = OrderSubmitted::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            id,
            emitter.account_id(),
            UUID4::new(),
            now,
            now,
            causation_id,
        );

        let event = OrderEventAny::Submitted(submitted);
        let mut next = order.clone();
        next.apply(event.clone())?;
        self.ledger.reserve(id, hold)?;
        if let Err(e) = self
            .publish_balance(emitter, now)
            .and_then(|()| emitter.try_send_order_event(event))
        {
            self.ledger.release(id);

            if let Err(e) = self.publish_balance(emitter, now) {
                log::warn!("Kalshi admission balance rollback could not be routed: {e}");
            }

            return Err(e);
        }

        self.start = self.start.min(order.ts_init());
        self.barrier
            .lock()
            .expect("settlement barrier lock")
            .track(order.instrument_id());
        self.orders.insert(
            id,
            PrivateOrder {
                source_ts: next.ts_last(),
                order: next.clone(),
                accounted: HashSet::new(),
            },
        );

        *order = next;
        Ok(())
    }

    fn check_reduction(
        &self,
        order: &OrderAny,
        position_qty: Option<Decimal>,
    ) -> anyhow::Result<()> {
        if !order.is_reduce_only() {
            return self.check_position_flow(order);
        }

        let id = order.instrument_id();
        let side = order.order_side();
        let net = self.positions.get(&id).copied().unwrap_or(Decimal::ZERO);
        anyhow::ensure!(
            net > Decimal::ZERO && side == OrderSide::Sell
                || net < Decimal::ZERO && side == OrderSide::Buy,
            "Kalshi reduce-only side does not reduce the account net"
        );
        let mut available = net
            .abs()
            .checked_sub(
                self.external_leaves
                    .get(&(id, side))
                    .copied()
                    .unwrap_or(Decimal::ZERO),
            )
            .context("Kalshi reducible quantity overflow")?;

        for context in self.orders.values() {
            let pending = &context.order;
            if !pending.is_closed() && pending.instrument_id() == id && pending.order_side() == side
            {
                available = available
                    .checked_sub(pending.leaves_qty().as_decimal())
                    .context("Kalshi reducible quantity overflow")?;
            }
        }

        anyhow::ensure!(
            order.quantity().as_decimal() <= available,
            "Kalshi reduce-only quantity exceeds the unreserved account net"
        );
        self.check_position_flow(order)?;
        let position_qty = position_qty
            .context("Kalshi reduce-only requires a strategy-owned canonical position")?;
        anyhow::ensure!(
            position_qty > Decimal::ZERO && side == OrderSide::Sell
                || position_qty < Decimal::ZERO && side == OrderSide::Buy,
            "Kalshi reduce-only side does not reduce the canonical position"
        );
        anyhow::ensure!(
            order.quantity().as_decimal() <= position_qty.abs(),
            "Kalshi reduce-only quantity exceeds the canonical position"
        );
        Ok(())
    }

    fn check_position_flow(&self, order: &OrderAny) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.orders.values().any(|context| {
                let pending = &context.order;
                !pending.is_closed()
                    && pending.instrument_id() == order.instrument_id()
                    && pending.strategy_id() == order.strategy_id()
                    && (order.is_reduce_only() || pending.is_reduce_only())
            }),
            "Kalshi reduce-only requires exclusive strategy-instrument order flow"
        );

        if order.is_reduce_only() {
            let id = order.instrument_id();
            let side = order.order_side();
            anyhow::ensure!(
                self.external_leaves
                    .get(&(id, side))
                    .is_none_or(Decimal::is_zero)
                    && !self.orders.values().any(|context| {
                        let pending = &context.order;
                        !pending.is_closed()
                            && pending.instrument_id() == id
                            && pending.order_side() == side
                            && pending.strategy_id().is_external()
                    }),
                "Kalshi reduce-only requires resolved external orders on its reducing side"
            );
        }

        Ok(())
    }

    pub(super) fn deny_submission(
        &mut self,
        order: &mut OrderAny,
        reason: &str,
        emitter: &ExecutionEventEmitter,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        let id = order.client_order_id();
        if let Some(prior) = self.orders.get(&id)
            && prior.order.status() != OrderStatus::Initialized
        {
            *order = prior.order.clone();
            return Ok(());
        }

        let now = get_atomic_clock_realtime().get_time_ns();

        let denied = OrderDenied::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            id,
            reason.into(),
            UUID4::new(),
            now,
            now,
            causation_id,
        );

        let event = OrderEventAny::Denied(denied);
        order.apply(event.clone())?;
        self.single_creates.remove(&id);

        self.orders.insert(
            id,
            PrivateOrder {
                source_ts: order.ts_last(),
                order: order.clone(),
                accounted: HashSet::new(),
            },
        );

        emitter.try_send_order_event(event)
    }

    pub(super) fn acknowledge(
        &mut self,
        id: ClientOrderId,
        venue_id: VenueOrderId,
        ts_event: UnixNanos,
        filled: Decimal,
        emitter: &ExecutionEventEmitter,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.bindings
                .get(&venue_id)
                .is_none_or(|owner| *owner == id),
            "Kalshi acknowledgement venue identity mismatch"
        );
        let context = self
            .orders
            .get_mut(&id)
            .context("Kalshi submission context missing")?;
        anyhow::ensure!(
            context
                .order
                .venue_order_id()
                .is_none_or(|known| known == venue_id),
            "Kalshi acknowledgement order identity mismatch"
        );

        let order = &context.order;
        let already_resolved = order.venue_order_id().is_some() || order.is_closed();
        let uncovered_fill = filled > order.filled_qty().as_decimal();
        let started = order.ts_init();
        let instrument_id = order.instrument_id();

        if !already_resolved {
            let now = get_atomic_clock_realtime().get_time_ns();

            let accepted = OrderAccepted::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                id,
                venue_id,
                emitter.account_id(),
                UUID4::new(),
                ts_event,
                now,
                false,
                causation_id,
            );

            let event = OrderEventAny::Accepted(accepted);
            let mut next = order.clone();
            next.apply(event.clone())?;
            emitter.try_send_order_event(event)?;
            context.order = next;
            self.single_creates.remove(&id);
            self.bind_order(venue_id, id);
        }

        if uncovered_fill {
            let sequence = self.next_notice();
            let notice = self.notices_orders.entry(venue_id).or_default();
            notice.filled = notice.filled.max(filled);
            notice.instrument = Some(instrument_id);
            notice.sequence = sequence;
            self.rewind_recovery(started);
            self.invalidate_coverage();
        }

        Ok(())
    }

    pub(super) fn resolve_mutation(
        &mut self,
        command: &Command,
        order: &OrderAny,
        reason: &str,
        denied: bool,
        emitter: &ExecutionEventEmitter,
    ) -> anyhow::Result<()> {
        let id = order.client_order_id();

        if !self
            .mutations
            .get(&id)
            .is_some_and(|pending| pending.command_id == command.id())
        {
            return Ok(());
        }

        if denied {
            self.mutations_dispatched.remove(&command.id());
            self.record_denial(command);
        }

        // A submission that is not admitted yet has no private order
        let Some(context) = self.orders.get_mut(&id) else {
            self.mutations.remove(&id);
            let event = command.outcome(order, reason, denied, emitter);
            return emitter.try_send_order_event(event);
        };

        if !context.order.is_closed() {
            let claimed = context.order.strategy_id().is_external()
                && context.order.strategy_id() != order.strategy_id();
            let event = if claimed {
                command.outcome_at(order, context.order.ts_last(), reason, denied, emitter)
            } else {
                command.outcome(&context.order, reason, denied, emitter)
            };

            if !claimed {
                let mut next = context.order.clone();
                next.apply(event.clone())?;
                context.order = next;
            }

            emitter.try_send_order_event(event)?;
        }

        self.mutations.remove(&id);
        Ok(())
    }

    pub(super) fn record_denial(&mut self, command: &Command) {
        if let Some(denied) = self.batches.get_mut(&command.causation_id()) {
            denied.push(command.client_order_id());
        }
    }

    pub(super) fn reject_submission(
        &mut self,
        id: ClientOrderId,
        reason: &str,
        due_post_only: bool,
        emitter: &ExecutionEventEmitter,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<()> {
        let rejection = self.stage_rejection(id, reason, due_post_only, emitter, causation_id)?;
        let ts_event = rejection.1.ts_event();
        self.route_rejection(id, rejection, emitter)?;
        self.publish_balance(emitter, ts_event)
    }

    pub(super) fn stage_rejection(
        &self,
        id: ClientOrderId,
        reason: &str,
        due_post_only: bool,
        emitter: &ExecutionEventEmitter,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<(OrderAny, OrderEventAny)> {
        let order = &self
            .orders
            .get(&id)
            .context("Kalshi submission context missing")?
            .order;
        anyhow::ensure!(
            order.venue_order_id().is_none() && !order.is_closed(),
            "Kalshi submission already has venue evidence"
        );
        let now = get_atomic_clock_realtime().get_time_ns();

        let rejected = OrderRejected::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            id,
            emitter.account_id(),
            reason.into(),
            UUID4::new(),
            now,
            now,
            false,
            due_post_only,
            causation_id,
        );

        let event = OrderEventAny::Rejected(rejected);
        let mut next = order.clone();
        next.apply(event.clone())?;
        Ok((next, event))
    }

    pub(super) fn route_rejection(
        &mut self,
        id: ClientOrderId,
        (next, event): (OrderAny, OrderEventAny),
        emitter: &ExecutionEventEmitter,
    ) -> anyhow::Result<&OrderAny> {
        let context = self
            .orders
            .get_mut(&id)
            .context("Kalshi submission context missing")?;
        emitter.try_send_order_event(event)?;
        context.order = next;
        self.single_creates.remove(&id);
        self.ledger.release(id);
        Ok(&context.order)
    }

    fn bind_order(&mut self, venue: VenueOrderId, client: ClientOrderId) {
        self.bindings.insert(venue, client);
        self.single_creates.venues.remove(venue.as_str());
    }

    fn bound_order(&self, venue: VenueOrderId) -> Option<&PrivateOrder> {
        self.orders.get(self.bindings.get(&venue)?)
    }

    pub(super) fn record_cross_rejection(&mut self, candidate: CrossCandidate) {
        self.bind_order(candidate.venue, candidate.client);
        self.notices_orders.remove(&candidate.venue);
    }

    pub(super) fn publish_balance(
        &self,
        emitter: &ExecutionEventEmitter,
        ts_event: UnixNanos,
    ) -> anyhow::Result<()> {
        // Recovery reports the holds once it reads the cash total
        if self.ledger.total_is_unknown() {
            return Ok(());
        }

        let balance = self.ledger.balance()?;

        // Only a recovered session marks the account state that readiness and final closes observe
        let info = self.epoch.map(|_| {
            Params::new(
                [(
                    SESSION_INFO_KEY.into(),
                    serde_json::Value::String(self.session.clone()),
                )]
                .into(),
            )
        });

        let account = AccountState::new(
            emitter.account_id(),
            AccountType::Cash,
            vec![balance],
            Vec::new(),
            true,
            UUID4::new(),
            ts_event,
            get_atomic_clock_realtime().get_time_ns(),
            Some(Currency::USD()),
        )
        .with_info(info);
        emitter.try_send_account_state(account)
    }

    pub(super) fn activate_recovery(
        &mut self,
        token: CancellationToken,
        cash: Option<StartupCash>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.recovery_registration.is_none(),
            "private recovery generation is still registered"
        );
        anyhow::ensure!(
            !token.is_cancelled(),
            "private recovery generation was canceled before startup"
        );
        self.recovery_registration = Some(RecoveryRegistration {
            token,
            retirement_session: UUID4::new().to_string(),
        });

        self.startup_cash = cash;
        Ok(())
    }

    pub(super) fn generation_allows_recovery(&self, token: &CancellationToken) -> bool {
        !token.is_cancelled()
            && self
                .recovery_registration
                .as_ref()
                .is_some_and(|active| active.token == *token)
    }

    pub(super) fn retire_recovery(
        &mut self,
        token: Option<&CancellationToken>,
        ready: &AtomicBool,
    ) {
        if token.is_some_and(|token| {
            self.recovery_registration
                .as_ref()
                .is_none_or(|active| active.token != *token)
        }) {
            return;
        }

        ready.store(false, AtomicOrdering::Release);
        self.startup_cash = None;
        self.epoch = None;

        if let Some(active) = self.recovery_registration.take() {
            self.session = active.retirement_session;
            self.barrier
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .invalidate(&self.session);
        }
    }

    pub(super) fn invalidate_coverage(&mut self) {
        self.session = UUID4::new().to_string();
        self.epoch = None;
        self.barrier
            .lock()
            .expect("settlement barrier lock")
            .invalidate(&self.session);
    }

    pub(super) fn notice(
        &mut self,
        message: &KalshiWsMessage,
        require_order_terms: bool,
        scope: Option<&AccountQuery>,
    ) -> anyhow::Result<()> {
        self.invalidate_coverage();

        match message {
            KalshiWsMessage::Fill(data) => self.notice_fill(&data.msg),
            KalshiWsMessage::UserOrder(data) => {
                self.notice_order(&data.msg, require_order_terms, scope)
            }
            KalshiWsMessage::MarketPosition(data) => self.notice_position(&data.msg),
            _ => Ok(()),
        }
    }

    fn notice_fill(&mut self, value: &serde_json::Value) -> anyhow::Result<()> {
        let venue = value["order_id"].as_str();
        let client = value["client_order_id"].as_str();
        self.observe_affirmative_order(client, venue);
        let raw = value
            .get("trade_id")
            .and_then(serde_json::Value::as_str)
            .context("private fill notification lacks stable identity")?;
        let id = TradeId::new_checked(raw)?;

        if let Some(alias) = value.get("fill_id").and_then(serde_json::Value::as_str) {
            anyhow::ensure!(
                alias == raw,
                "private fill notification identities disagree"
            );
        }

        let instrument_id = value
            .get("market_ticker")
            .and_then(serde_json::Value::as_str)
            .context("private fill notification lacks market identity")
            .and_then(crate::common::parse::parse_instrument_id);

        let start = notice_ts(value, "ts_ms", 1_000_000)
            .or_else(|| notice_ts(value, "ts", 1_000_000_000))
            .unwrap_or_default();
        let order = venue.map(VenueOrderId::new_checked).transpose();

        let sequence = self.next_notice();

        let prior = self.notices_fills.get(&id).copied();
        if let Some(prior) = prior {
            for venue in [prior.order, prior.disputed_order].into_iter().flatten() {
                self.observe_affirmative_order(None, Some(venue.as_str()));
            }
        }

        let prior = prior.as_ref();
        let instrument = instrument_id
            .as_ref()
            .ok()
            .copied()
            .or_else(|| prior.and_then(|notice| notice.instrument));
        let venue_order = order
            .as_ref()
            .ok()
            .copied()
            .flatten()
            .or_else(|| prior.and_then(|notice| notice.order));
        let disputed_order = prior
            .filter(|notice| notice.instrument == instrument && notice.order == venue_order)
            .and_then(|notice| notice.disputed_order);
        let notice = FillNotice {
            instrument,
            order: venue_order,
            disputed_order,
            ts_event: start,
            sequence,
        };

        self.notices_fills.insert(id, notice);
        self.rewind_recovery(start);
        instrument_id?;
        order?;
        Ok(())
    }

    pub(super) fn check_startup_cash(
        &mut self,
        balance_seconds: u64,
        fills: &[Fill],
    ) -> anyhow::Result<()> {
        let Some(cash) = &mut self.startup_cash else {
            return Ok(());
        };

        for fill in fills {
            let ts = timestamp(&fill.created_time)?;
            if ts >= cash.started_at {
                cash.latest_fill_ts = cash.latest_fill_ts.max(ts);
            }
        }

        if !cash.covers(balance_seconds) {
            self.invalidate_coverage();
            anyhow::bail!("Kalshi startup balance predates a recovered fill");
        }

        Ok(())
    }

    fn notice_order(
        &mut self,
        value: &serde_json::Value,
        require_terms: bool,
        scope: Option<&AccountQuery>,
    ) -> anyhow::Result<()> {
        let client = value["client_order_id"].as_str();
        let raw_venue = value["order_id"].as_str();
        let id = raw_venue
            .context("private order notification lacks identity")
            .and_then(|venue| Ok(VenueOrderId::new_checked(venue)?));

        if id.is_err()
            || matches!(value["status"].as_str(), Some("resting" | "executed"))
            || EXECUTION_AMOUNTS
                .into_iter()
                .chain(["fill_count_fp"])
                .any(|key| {
                    FixedPoint::deserialize(&value[key])
                        .is_ok_and(|amount| amount.0 > Decimal::ZERO)
                })
        {
            self.observe_affirmative_order(client, raw_venue);
        }

        let id = id?;
        let updated = value
            .get("last_updated_ts_ms")
            .and_then(serde_json::Value::as_u64)
            .map(|time| {
                time.checked_mul(1_000_000)
                    .context("private order notification timestamp overflow")
            })
            .transpose()
            .map(|timestamp| timestamp.map(UnixNanos::from));

        let instrument_id = value
            .get("ticker")
            .and_then(serde_json::Value::as_str)
            .and_then(|ticker| parse_instrument_id(ticker).ok());

        let cross_client = self.post_only_cross_client(value, instrument_id);
        let client = client.and_then(|client| ClientOrderId::new_checked(client).ok());
        if let Some(client) = client {
            if self.bindings.contains_key(&id) {
                self.single_creates.remove(&client);
            } else {
                self.single_creates.observe(Some(client), id.as_str());
            }
        }

        let complete_cross = updated.is_ok()
            && cross_client
                .zip(scope)
                .is_some_and(|(client, scope)| self.complete_cross_terms(client, value, scope));
        let sequence = self.next_notice();
        let notice = self
            .notices_orders
            .entry(id)
            .or_insert_with(|| OrderNotice {
                post_only_cross_client: cross_client,
                complete_cross,
                client,
                ..OrderNotice::default()
            });

        if notice.post_only_cross_client != cross_client {
            notice.post_only_cross_client = None;
        }

        notice.client = notice.client.or(client);
        notice.complete_cross &= complete_cross;
        notice.instrument = notice.instrument.or(instrument_id);
        notice.sequence = sequence;
        let updated = updated.inspect_err(|_| notice.retain_partial(None))?;
        notice.updated = notice.updated.max(updated);
        let filled = value
            .get("fill_count_fp")
            .context("private order notification lacks filled count")
            .and_then(|value| Ok(FixedPoint::deserialize(value)?))
            .inspect_err(|_| notice.retain_partial(updated))?;
        anyhow::ensure!(
            filled.0 >= Decimal::ZERO,
            "negative private order notification count"
        );
        notice.filled = notice.filled.max(filled.0);
        let terms = notice.retain_terms(value, updated, require_terms);
        let filled = notice.filled;
        let bound = self.bound_order(id);
        let has_new_fills =
            bound.is_some_and(|context| filled > context.order.filled_qty().as_decimal());

        if self.has_external_order(id) && !has_new_fills {
            return terms;
        }

        let start = bound
            .map(|context| context.order.ts_init())
            .or_else(|| notice_ts(value, "created_ts_ms", 1_000_000))
            .unwrap_or_default();

        self.rewind_recovery(start);
        terms
    }

    pub(super) fn record_single_create(&mut self, order: &OrderAny, request: &CreateOrderRequest) {
        if order.order_type() == OrderType::Limit
            && order.is_post_only()
            && order.order_list_id().is_none()
            && !order.strategy_id().is_external()
        {
            self.single_creates.pending.insert(
                order.client_order_id(),
                SingleCreateEvidence {
                    self_trade_prevention_type: request.self_trade_prevention_type,
                    cancel_order_on_pause: request.cancel_order_on_pause.unwrap_or_default(),
                    ambiguous: false,
                    venue: None,
                },
            );
        }
    }

    pub(super) fn resolve_single_create(&mut self, order: &OrderAny, disqualified: bool) {
        let id = order.client_order_id();

        if self
            .orders
            .get(&id)
            .is_some_and(|context| same_unbound_submission(order, &context.order))
        {
            if disqualified {
                self.single_creates.remove(&id);
            } else if let Some(evidence) = self.single_creates.pending.get_mut(&id) {
                evidence.ambiguous = true;
            }
        }
    }

    pub(super) fn has_single_creates(&self) -> bool {
        !self.single_creates.pending.is_empty()
    }

    pub(super) fn observe_affirmative_order(&mut self, client: Option<&str>, venue: Option<&str>) {
        if !self.has_single_creates() {
            return;
        }

        if let Some(client) = client.and_then(existing_client_id) {
            self.single_creates.remove(&client);
        }

        let Some(raw) = venue.filter(|raw| {
            nautilus_core::correctness::check_valid_string_ascii(raw, "venue_order_id").is_ok()
        }) else {
            return;
        };

        if let Some(venue) = ustr::Ustr::from_existing(raw)
            .and_then(|id| VenueOrderId::new_checked(id.as_str()).ok())
        {
            if let Some(client) = self
                .notices_orders
                .get(&venue)
                .and_then(|notice| notice.client)
            {
                self.single_creates.remove(&client);
            }

            if let Some(client) = self.bindings.get(&venue) {
                self.single_creates.remove(client);
                return;
            }
        }

        self.single_creates.observe(None, raw);
    }

    pub(super) fn observe_recovery_source(
        &mut self,
        sources: &mut RecoverySources,
        source: RecoverySource<'_>,
    ) {
        if !self.has_single_creates() {
            return;
        }

        match source {
            RecoverySource::Order(order) => {
                let venue = order.order_id.as_str();
                sources.insert(venue.to_owned());
                let client = existing_client_id(&order.client_order_id);
                if let Some(id) = client
                    && let Some(evidence) = self.single_creates.pending.get(&id)
                    && evidence.matches_cancellation(&self.orders[&id].order, order)
                {
                    self.single_creates.observe(client, venue);
                } else {
                    self.observe_affirmative_order(Some(&order.client_order_id), Some(venue));
                }
            }
            RecoverySource::Fill(fill) => {
                let venue = fill.order_id.as_str();
                sources.insert(venue.to_owned());
                self.observe_affirmative_order(None, Some(venue));
            }
        }
    }

    fn complete_cross_terms(
        &self,
        client: ClientOrderId,
        value: &Value,
        scope: &AccountQuery,
    ) -> bool {
        let context = &self.orders[&client];
        let order = &context.order;

        let Some(evidence) = self.single_creates.pending.get(&client) else {
            return false;
        };

        let aliases = ["subaccount", "subaccount_number"];

        let accounts_match = aliases.iter().all(|key| {
            value
                .get(key)
                .is_none_or(|account| account.as_u64() == Some(u64::from(scope.subaccount)))
        }) && (scope.subaccount == 0
            || aliases.iter().any(|key| value.get(key).is_some()));

        accounts_match
            && value["exchange_index"].as_u64() == Some(u64::from(scope.exchange_index))
            && order.status() == OrderStatus::Submitted
            && order.venue_order_id().is_none()
            && value.get("self_trade_prevention_type").is_none_or(|stp| {
                SelfTradePrevention::deserialize(stp).ok()
                    == Some(evidence.self_trade_prevention_type)
            })
            && value
                .get("cancel_order_on_pause")
                .is_none_or(|cancel| cancel.as_bool() == Some(evidence.cancel_order_on_pause))
            && FixedPoint::deserialize(&value["initial_count_fp"])
                .is_ok_and(|count| count.0 == order.quantity().as_decimal())
            && EXECUTION_AMOUNTS.into_iter().all(|key| {
                FixedPoint::deserialize(&value[key]).is_ok_and(|amount| amount.0.is_zero())
            })
            && RecoveryOrderTerms::deserialize(value).is_ok_and(|terms| terms.matches_cross(order))
    }

    pub(super) fn cross_candidates(
        &self,
        reject_through: u64,
        account: AccountId,
        sources: &RecoverySources,
        snapshot: &KalshiExecutionSnapshot,
        plans: &[OrderPlan],
    ) -> Vec<CrossCandidate> {
        if !self.has_single_creates() {
            return Vec::new();
        }

        let barrier = self.barrier.lock().expect("settlement barrier lock");

        let mut candidates: Vec<_> = self
            .notices_orders
            .iter()
            .filter_map(|(&venue, notice)| {
                let client = notice.post_only_cross_client?;
                let candidate = CrossCandidate { client, venue };
                (self.cross_is_current(candidate, reject_through, account, &barrier)
                    && !sources.contains(venue.as_str())
                    && !snapshot.orders.iter().any(|row| {
                        row.order_id == venue.as_str() || row.client_order_id == client.as_str()
                    })
                    && !snapshot
                        .fills
                        .iter()
                        .any(|fill| fill.order_id == venue.as_str())
                    && !plans.iter().any(|plan| {
                        plan.venue_id == venue
                            || plan.original.client_order_id() == client
                            || plan.result.client_order_id() == client
                            || plan.fresh.iter().any(|(_, fill)| {
                                fill.venue_order_id == venue || fill.client_order_id == Some(client)
                            })
                    }))
                .then_some(candidate)
            })
            .collect();

        candidates.sort_unstable_by(|a, b| {
            a.client
                .as_str()
                .cmp(b.client.as_str())
                .then_with(|| a.venue.as_str().cmp(b.venue.as_str()))
        });

        candidates
    }

    pub(super) fn cross_is_current(
        &self,
        CrossCandidate { client, venue }: CrossCandidate,
        reject_through: u64,
        account: AccountId,
        barrier: &SettlementBarrier,
    ) -> bool {
        let Some(context) = self.orders.get(&client) else {
            return false;
        };

        let order = &context.order;

        let Some(evidence) = self.single_creates.pending.get(&client) else {
            return false;
        };

        let Some(notice) = self.notices_orders.get(&venue) else {
            return false;
        };

        let Some(price) = order.price() else {
            return false;
        };

        evidence.ambiguous
            && evidence.venue.as_deref() == Some(venue.as_str())
            && order.status() == OrderStatus::Submitted
            && order.account_id() == Some(account)
            && order.order_list_id().is_none()
            && order.venue_order_ids().is_empty()
            && order.trade_ids().is_empty()
            && !order.events_ref().iter().any(|event| {
                matches!(
                    event,
                    OrderEventAny::Accepted(_)
                        | OrderEventAny::Filled(_)
                        | OrderEventAny::FillVoided(_)
                )
            })
            && notice.complete_cross
            && notice.sequence <= reject_through
            && notice.post_only_cross_client == Some(client)
            && notice.matches_post_only_cross(context)
            && !self.notices_orders.iter().any(|(&id, other)| {
                id != venue
                    && (other.client == Some(client)
                        || other
                            .terms
                            .iter()
                            .any(|t| t.observed.client_order_id == client.as_str()))
            })
            && !self
                .notices_fills
                .values()
                .any(|fill| fill.order == Some(venue) || fill.disputed_order == Some(venue))
            && !self.bindings.contains_key(&venue)
            && !self.bindings.values().any(|&bound| bound == client)
            && account::hold(
                order.order_side(),
                order.leaves_qty().as_decimal(),
                price.as_decimal(),
            )
            .is_ok_and(|hold| self.ledger.client_reservation(client) == Some(hold))
            && !self.ledger.has_external(venue)
            && !self.reports_admitted
            && !barrier.cross_conflicts(client, venue)
    }

    fn post_only_cross_client(
        &self,
        value: &serde_json::Value,
        instrument_id: Option<InstrumentId>,
    ) -> Option<ClientOrderId> {
        if value
            .get("last_update_reason")?
            .as_str()?
            .parse::<OrderUpdateReason>()
            .ok()?
            != OrderUpdateReason::PostOnlyCrossCancel
        {
            return None;
        }

        let client = ClientOrderId::new_checked(value.get("client_order_id")?.as_str()?).ok()?;
        let order = &self.orders.get(&client)?.order;
        let account = value.get("subaccount");
        let account_number = value.get("subaccount_number");

        // Ingress already scopes the message. Validate aliases and fields it can skip
        if instrument_id != Some(order.instrument_id())
            || !cross_expiry_matches(order, value)
            || order.strategy_id().is_external()
            || [account, account_number, value.get("exchange_index")]
                .into_iter()
                .flatten()
                .any(|field| u32::deserialize(field).is_err())
            || account
                .zip(account_number)
                .is_some_and(|(left, right)| left != right)
            || value
                .get("post_only")
                .is_some_and(|flag| flag.as_bool() != Some(true))
        {
            return None;
        }

        let amount_matches = |key, expected| {
            value.get(key).is_none_or(|field| {
                FixedPoint::deserialize(field).is_ok_and(|amount| amount.0 == expected)
            })
        };

        if !amount_matches("initial_count_fp", order.quantity().as_decimal())
            || EXECUTION_AMOUNTS
                .into_iter()
                .chain(["fill_count_fp", "remaining_count_fp"])
                .any(|key| !amount_matches(key, Decimal::ZERO))
        {
            return None;
        }

        if let Some(no) = value.get("no_price_dollars") {
            let yes = FixedPoint::deserialize(value.get("yes_price_dollars")?).ok()?;
            reports::complementary(yes, FixedPoint::deserialize(no).ok()?).ok()?;
        }

        Some(client)
    }

    fn notice_position(&mut self, value: &serde_json::Value) -> anyhow::Result<()> {
        let ticker = value
            .get("market_ticker")
            .and_then(serde_json::Value::as_str)
            .context("private position notification lacks market identity")?;
        let id = crate::common::parse::parse_instrument_id(ticker)?;

        let sequence = self.next_notice();
        let notice = self.notices_positions.entry(id).or_default();
        notice.sequence = sequence;
        notice.economics = None;
        let volume: FixedPoint = serde_json::from_value(
            value
                .get("volume_fp")
                .context("private position notification lacks traded volume")?
                .clone(),
        )?;
        anyhow::ensure!(
            volume.0 >= Decimal::ZERO,
            "negative private position traded volume"
        );
        notice.volume = notice.volume.max(volume.0);
        notice.economics = Some(serde_json::from_value(value.clone())?);
        Ok(())
    }

    fn next_notice(&mut self) -> u64 {
        self.notices_sequence += 1;
        self.notices_sequence
    }

    // Advancing the window keeps the history of notices received after the pass's cutoff
    fn rewind_recovery(&mut self, start: UnixNanos) {
        self.start = self.start.min(start);
        self.notices_start = Some(
            self.notices_start
                .map_or(start, |notices| notices.min(start)),
        );
    }

    pub(super) fn recovery_targets(&self) -> Vec<InstrumentId> {
        self.positions
            .iter()
            .filter(|(_, net)| !net.is_zero())
            .map(|(id, _)| *id)
            .chain(self.notices_positions.keys().copied())
            .collect()
    }

    pub(super) fn external_order_notices(&self) -> Vec<VenueOrderId> {
        self.notices_orders
            .keys()
            .filter(|id| self.has_external_order(**id))
            .copied()
            .collect()
    }

    fn has_external_order(&self, id: VenueOrderId) -> bool {
        self.ledger.has_external(id)
            || self
                .bound_order(id)
                .is_some_and(|context| context.order.strategy_id().is_external())
    }

    // REST reads that follow the cutoff must cover every notice up to it
    pub(super) fn begin_recovery(&mut self) -> u64 {
        self.notices_start = None;
        self.notices_sequence
    }

    pub(super) fn begin_recovery_reads(&mut self) -> u64 {
        self.reports_admitted = false;
        self.notices_sequence
    }

    pub(super) fn check_notices(
        &mut self,
        snapshot: &KalshiExecutionSnapshot,
        plans: &[OrderPlan],
        concurrent: &RecoveryNotices,
        cutoff: u64,
        crosses: &[CrossCandidate],
    ) -> anyhow::Result<()> {
        // A confirmed order version can be superseded while fill coverage catches up
        let order_coverage =
            self.check_order_notices_with_crosses(&snapshot.orders, cutoff, crosses);
        let fills: HashMap<_, _> = snapshot
            .fills
            .iter()
            .map(|fill| (fill.fill_id.as_str(), fill))
            .collect();

        for (id, notice) in self
            .notices_fills
            .iter_mut()
            .filter(|(_, notice)| notice.sequence <= cutoff)
        {
            if notice
                .order
                .and_then(|order| self.bindings.get(&order))
                .and_then(|id| self.orders.get(id))
                .is_some_and(|order| notice.is_accounted(id, order))
            {
                continue;
            }

            let fill = fills
                .get(id.as_str())
                .context("REST recovery does not yet cover received fill identities")?;

            if let Some(expected) = notice.instrument {
                let actual = crate::common::parse::parse_instrument_id(&fill.ticker)?;
                anyhow::ensure!(
                    actual == expected,
                    "REST recovery does not yet cover received fill identities"
                );
            }

            // Coverage is per notice. A fill row for another venue order stays in the snapshot.
            if let Some(expected) = notice.order {
                anyhow::ensure!(
                    fill.order_id.as_str() == expected.as_str(),
                    "REST recovery does not yet cover received fill identities"
                );
            }

            notice.ts_event = timestamp(&fill.created_time)?;
        }

        order_coverage?;
        self.check_position_notices(snapshot, plans, &concurrent.positions, cutoff)
    }

    pub(super) fn check_recovery_notices(
        &mut self,
        snapshot: &KalshiExecutionSnapshot,
        plans: &[OrderPlan],
        concurrent: &RecoveryNotices,
        cutoff: u64,
    ) -> anyhow::Result<()> {
        self.check_recovery_notices_with_crosses(snapshot, plans, concurrent, cutoff, &[])
    }

    pub(super) fn check_recovery_notices_with_crosses(
        &mut self,
        snapshot: &KalshiExecutionSnapshot,
        plans: &[OrderPlan],
        concurrent: &RecoveryNotices,
        cutoff: u64,
        crosses: &[CrossCandidate],
    ) -> anyhow::Result<()> {
        self.check_notices(snapshot, plans, concurrent, cutoff, crosses)?;

        for (trade_id, notice) in &self.notices_fills {
            let Some(venue_id) = notice.order.filter(|_| notice.sequence <= cutoff) else {
                continue;
            };

            let accounted = self
                .bound_order(venue_id)
                .is_some_and(|order| notice.is_accounted(trade_id, order));
            anyhow::ensure!(
                accounted
                    || plans.iter().any(|plan| {
                        plan.venue_id == venue_id
                            && plan
                                .fresh
                                .iter()
                                .any(|(_, fill)| fill.trade_id == *trade_id)
                    }),
                "REST recovery does not yet cover received fill identities"
            );
        }
        Ok(())
    }

    pub(super) fn check_order_notices<'a>(
        &mut self,
        orders: impl IntoIterator<Item = &'a VenueOrder>,
        cutoff: u64,
    ) -> anyhow::Result<()> {
        self.check_order_notices_with_crosses(orders, cutoff, &[])
    }

    fn check_order_notices_with_crosses<'a>(
        &mut self,
        orders: impl IntoIterator<Item = &'a VenueOrder>,
        cutoff: u64,
        crosses: &[CrossCandidate],
    ) -> anyhow::Result<()> {
        let orders: HashMap<_, _> = orders
            .into_iter()
            .map(|order| (order.order_id.as_str(), order))
            .collect();

        let mut coverage = Ok(());

        for (id, notice) in self
            .notices_orders
            .iter_mut()
            .filter(|(_, notice)| notice.sequence <= cutoff)
        {
            let result = match orders.get(id.as_str()) {
                Some(order) => notice.check(order),
                None => {
                    let covered = notice
                        .post_only_cross_client
                        .and_then(|client| self.orders.get(&client))
                        .is_some_and(|order| {
                            let client = order.order.client_order_id();
                            notice.covered_by_post_only_rejection(order)
                                && self
                                    .bindings
                                    .iter()
                                    .all(|(venue, owner)| (venue == id) == (*owner == client))
                        })
                        && !self.ledger.has_external(*id);

                    (covered
                        || crosses.iter().any(|candidate| {
                            candidate.venue == *id
                                && notice.post_only_cross_client == Some(candidate.client)
                        }))
                    .then_some(())
                    .context("REST recovery lacks a notified order")
                }
            };
            coverage = coverage.and(result);
        }

        coverage
    }

    fn check_position_notices(
        &mut self,
        snapshot: &KalshiExecutionSnapshot,
        plans: &[OrderPlan],
        concurrent: &HashSet<InstrumentId>,
        cutoff: u64,
    ) -> anyhow::Result<()> {
        if self.notices_positions.is_empty() {
            return Ok(());
        }

        let orders: HashMap<_, _> = self
            .orders
            .values()
            .map(|context| (context.order.client_order_id(), &context.order))
            .chain(
                plans
                    .iter()
                    .map(|plan| (plan.result.client_order_id(), &plan.result)),
            )
            .collect();

        for (id, notice) in self
            .notices_positions
            .iter()
            .filter(|(_, notice)| notice.sequence <= cutoff)
        {
            let economics = notice
                .economics
                .as_ref()
                .context("private position notification remains malformed")?;
            let position = snapshot
                .positions
                .iter()
                .chain(&snapshot.positions_settled)
                .find(|position| position.ticker == id.symbol.as_str())
                .context("REST recovery lacks a notified position")?;
            // WebSocket realized PnL includes fees; REST realized PnL excludes them
            let net_pnl = position
                .realized_pnl_dollars
                .0
                .checked_sub(position.fees_paid_dollars.0)
                .context("private position PnL overflow")?;
            anyhow::ensure!(
                position.position_fp == economics.position_fp
                    && net_pnl == economics.realized_pnl_dollars.0
                    && position.fees_paid_dollars == economics.fees_paid_dollars,
                "REST position does not yet cover notified economics"
            );

            let fills_notified = self
                .notices_fills
                .values()
                .any(|notice| notice.sequence <= cutoff && notice.instrument == Some(*id));

            let concurrent = concurrent.contains(id);
            if fills_notified && !concurrent {
                continue;
            }

            // Only retained coverage is bounded by newer execution evidence
            if !concurrent && let Some(&covered) = self.covered_fills.get(id) {
                let latest = plans
                    .iter()
                    .filter(|plan| plan.result.instrument_id() == *id)
                    .flat_map(|plan| {
                        plan.fresh
                            .iter()
                            .map(|(_, fill)| fill.ts_event)
                            .chain([plan.source_ts])
                    })
                    .fold(covered, Ord::max);

                let updated = timestamp(&Field::Value(position.last_updated_ts))?;
                if updated <= latest {
                    continue;
                }

                self.start = self
                    .orders
                    .values()
                    .filter(|context| context.order.instrument_id() == *id)
                    .fold(self.start, |start, context| {
                        start.min(context.order.ts_init())
                    });
            }

            let volume = orders
                .values()
                .filter(|order| order.instrument_id() == *id)
                .try_fold(Decimal::ZERO, |total, order| {
                    total
                        .checked_add(order.filled_qty().as_decimal())
                        .context("private traded volume overflow")
                })?;

            anyhow::ensure!(
                volume >= notice.volume,
                "REST recovery does not yet cover notified traded volume"
            );
        }

        Ok(())
    }

    pub(super) fn record_execution(&mut self, plans: &[OrderPlan]) {
        for plan in plans {
            let instrument = plan.result.instrument_id();
            for notice in self.notices_fills.values_mut() {
                if notice.instrument == Some(instrument) {
                    notice.ts_event = notice.ts_event.max(plan.source_ts);
                }
            }

            if let Some(timestamp) = self.covered_fills.get_mut(&instrument) {
                *timestamp = (*timestamp).max(plan.source_ts);
            }
        }
    }

    pub(super) fn has_fill_notice(&self, instrument_id: InstrumentId) -> bool {
        self.covered_fills.contains_key(&instrument_id)
            || self
                .notices_fills
                .values()
                .any(|notice| notice.instrument == Some(instrument_id))
    }

    pub(super) fn observe_recovery_fill(&mut self, fill: &Fill) -> Option<VenueOrderId> {
        let id = TradeId::new_checked(&fill.fill_id).ok()?;
        let notice = self.notices_fills.get_mut(&id)?;
        let expected = notice.order?;
        let same_market = notice
            .instrument
            .is_some_and(|id| id.symbol.as_str() == fill.ticker)
            && fill.market_ticker == fill.ticker;

        if same_market
            && expected.as_str() != fill.order_id
            && let Ok(actual) = VenueOrderId::new_checked(&fill.order_id)
        {
            notice.disputed_order.get_or_insert(actual);
        }

        if same_market {
            self.observe_affirmative_order(None, Some(expected.as_str()));
            self.observe_affirmative_order(None, Some(&fill.order_id));
        }

        same_market.then_some(expected)
    }

    pub(super) fn order_fills_covered<'a>(
        &self,
        context: &OrderAny,
        source: &VenueOrder,
        fills: impl Iterator<Item = &'a Fill>,
    ) -> bool {
        let recorded: HashSet<_> = context.trade_ids().into_iter().copied().collect();

        let filled = fills
            .filter(|fill| fill.order_id == source.order_id)
            .filter(|fill| {
                TradeId::new_checked(&fill.fill_id).is_ok_and(|id| {
                    !recorded.contains(&id)
                        && !self.fill_accounted(context.client_order_id(), id)
                        && !self.mismatched_fill_identity(
                            id,
                            &source.order_id,
                            context.instrument_id(),
                        )
                })
            })
            .try_fold(context.filled_qty().as_decimal(), |total, fill| {
                total.checked_add(fill.count_fp.0)
            });

        filled.is_some_and(|filled| filled >= source.fill_count_fp.0)
    }

    pub(super) fn has_disputed_fill(
        &self,
        instrument: InstrumentId,
        venue_order: VenueOrderId,
    ) -> bool {
        self.notices_fills.values().any(|notice| {
            notice.instrument == Some(instrument) && notice.disputed_order == Some(venue_order)
        })
    }

    fn mismatched_fill_notice(&self, fill: &FillReport) -> bool {
        self.mismatched_fill_identity(
            fill.trade_id,
            fill.venue_order_id.as_str(),
            fill.instrument_id,
        )
    }

    fn mismatched_fill_identity(
        &self,
        trade_id: TradeId,
        venue_order_id: &str,
        instrument_id: InstrumentId,
    ) -> bool {
        self.notices_fills.get(&trade_id).is_some_and(|notice| {
            notice.order.is_some_and(|expected| {
                expected.as_str() != venue_order_id
                    || notice.instrument.is_some_and(|id| id != instrument_id)
            })
        })
    }

    pub(super) fn clear_notices(&mut self, cutoff: u64, crosses: &[CrossCandidate]) {
        for notice in self
            .notices_fills
            .values()
            .filter(|notice| notice.sequence <= cutoff)
        {
            if let Some(instrument) = notice.instrument {
                self.covered_fills
                    .entry(instrument)
                    .and_modify(|timestamp| *timestamp = (*timestamp).max(notice.ts_event))
                    .or_insert(notice.ts_event);
            }
        }

        // A position notice that stays past the cutoff still relies on these explicit fills
        for (instrument, _) in self
            .notices_positions
            .iter()
            .filter(|(_, notice)| notice.sequence <= cutoff)
        {
            self.covered_fills.remove(instrument);
        }

        self.notices_fills
            .retain(|_, notice| notice.sequence > cutoff);
        self.notices_orders.retain(|id, notice| {
            notice.sequence > cutoff || crosses.iter().any(|candidate| candidate.venue == *id)
        });

        self.notices_positions
            .retain(|_, notice| notice.sequence > cutoff);
    }

    // A notice without market identity can describe execution on any market
    pub(super) fn has_market_notice(&self, instrument_id: InstrumentId) -> bool {
        self.notices_positions.contains_key(&instrument_id)
            || self
                .notices_fills
                .values()
                .any(|notice| notice.instrument.is_none_or(|id| id == instrument_id))
            || self
                .notices_orders
                .values()
                .any(|notice| notice.instrument.is_none_or(|id| id == instrument_id))
    }

    pub(super) fn advance_recovery(&mut self, start: UnixNanos) {
        let start = self
            .orders
            .values()
            .filter(|context| {
                !context.order.is_closed() && context.order.venue_order_id().is_none()
            })
            .fold(start, |start, context| start.min(context.order.ts_init()));

        let start = self
            .notices_start
            .map_or(start, |notices| start.min(notices));

        self.start = self
            .barrier
            .lock()
            .expect("settlement barrier lock")
            .recovery_start(start, self.start);
    }

    pub(super) fn source_order(&self, value: &VenueOrder) -> anyhow::Result<Option<OrderAny>> {
        let venue_id = VenueOrderId::new_checked(&value.order_id)?;
        let wire_id = reports::client_order_id(&value.client_order_id)?;

        let by_venue = self.bound_order(venue_id);
        let by_client = wire_id.and_then(|id| self.orders.get(&id));
        anyhow::ensure!(
            by_venue
                .zip(by_client)
                .is_none_or(|(a, b)| a.order.client_order_id() == b.order.client_order_id()),
            "private order identities disagree"
        );
        let order = by_client.or(by_venue);
        if order.is_none() && wire_id.is_none() {
            let id = ClientOrderId::new_checked(&value.order_id)?;
            anyhow::ensure!(
                !self.orders.contains_key(&id),
                "recovered order identity conflicts with an existing order"
            );
        }

        if let Some(order) = order {
            let rejected = order.order.status() == OrderStatus::Rejected;

            let unsent = order.order.status() == OrderStatus::Denied
                || rejected
                    && order.order.events().into_iter().any(|event| {
                        matches!(
                            event,
                            OrderEventAny::Rejected(rejected) if rejected.reason.as_str() == submit::NOT_SENT_REASON
                        )
                    });

            let recoverable_rejection =
                value.status == VenueStatus::Canceled && value.fill_count_fp.0.is_zero();

            anyhow::ensure!(
                !unsent && (!rejected || recoverable_rejection),
                "venue evidence conflicts with an unsent Kalshi order"
            );
            anyhow::ensure!(
                order.order.venue_order_id().is_none_or(|id| id == venue_id)
                    && wire_id.is_none_or(|id| id == order.order.client_order_id()),
                "private venue order binding mismatch"
            );
        }

        Ok(order.map(|context| context.order.clone()))
    }

    /// Plans the order and fill events one venue order requires.
    ///
    /// Returns `Ok(None)` when the venue record is already covered. The plan is not emitted until
    /// [`Self::apply_plans`].
    ///
    /// Owned limit orders retain independently valid fills with an unmapped type or status.
    /// These plans keep recovery unresolved. Fills that require unconfirmed quantity wait for
    /// authoritative order terms.
    ///
    /// # Errors
    ///
    /// Returns an error if identity, counts, prices, or timestamps are inconsistent, an external
    /// order has an unmapped classification, or fills require unconfirmed order quantity.
    pub fn plan_order(
        &self,
        source: &VenueOrder,
        fills: &[FillReport],
        instrument: &BinaryOption,
        emitter: &ExecutionEventEmitter,
        ts_init: UnixNanos,
    ) -> anyhow::Result<Option<OrderPlan>> {
        let order = self
            .recovery_order(source, instrument, emitter, ts_init)?
            .context("external Kalshi order lacks recoverable quantity")?;
        let fills = RecoveryFills::new(order.client_order_id(), order.events_ref().iter(), fills);
        let plan =
            self.plan_recovered_order(source, &fills, instrument, emitter, ts_init, order.clone())?;
        anyhow::ensure!(
            plan.as_ref().is_none_or(|plan| !plan.incomplete_fills),
            IncompleteFillCoverage
        );
        Ok(plan)
    }

    pub(super) fn plan_recovered_order(
        &self,
        source: &VenueOrder,
        fills: &RecoveryFills<'_>,
        instrument: &BinaryOption,
        emitter: &ExecutionEventEmitter,
        ts_init: UnixNanos,
        mut order: OrderAny,
    ) -> anyhow::Result<Option<OrderPlan>> {
        let context = OrderContext::from(&order);
        let mapped =
            source.order_type == VenueOrderType::Limit && source.status != VenueStatus::Unknown;

        if !mapped {
            log::warn!(
                "Observed unmapped Kalshi order classification, order_id={}, ticker={}, type={:?}, status={:?}",
                source.order_id,
                source.ticker,
                source.order_type,
                source.status
            );
            anyhow::ensure!(
                !order.strategy_id().is_external(),
                "unmapped external Kalshi order classification"
            );
        }

        let id = context.identity.client_order_id;
        let venue_id = VenueOrderId::new_checked(&source.order_id)?;
        let ts_accepted = timestamp(&source.created_time)?;
        let ts_last = timestamp(&source.last_update_time)?;
        anyhow::ensure!(
            ts_last >= ts_accepted,
            "private order timestamps out of sequence"
        );
        anyhow::ensure!(
            context.identity.instrument_id == instrument.id
                && order
                    .account_id()
                    .is_none_or(|id| id == emitter.account_id())
                && (source.order_type == VenueOrderType::Limit
                    || matches!(source.order_type, VenueOrderType::Other(_)))
                && context.identity.order_type == OrderType::Limit
                && reports::direction(source.book_side, source.outcome_side)?
                    == context.identity.order_side,
            "private order identity or direction mismatch"
        );
        reports::complementary(source.yes_price_dollars, source.no_price_dollars)?;
        anyhow::ensure!(
            source.fill_count_fp.0 >= Decimal::ZERO && source.remaining_count_fp.0 >= Decimal::ZERO,
            "negative private order count"
        );
        anyhow::ensure!(
            source.status != VenueStatus::Executed
                || source.remaining_count_fp.0.is_zero() && source.fill_count_fp.0 > Decimal::ZERO,
            "invalid executed order counts"
        );

        self.check_settled_order(source, fills.reports, &order, instrument.id)?;

        if self.order_is_stale(source, fills.reports, &order, ts_last) {
            return Ok(None);
        }

        let held = source.status == VenueStatus::Canceled
            && self.order_awaits_fills(venue_id, source, fills.reports);
        let mut fresh_fills = Vec::new();
        let mut effective_trades = None;
        let mut filled = order.filled_qty().as_decimal();

        for fill in fills.reports {
            if self.fill_accounted(id, fill.trade_id) {
                continue;
            }

            anyhow::ensure!(
                fill.instrument_id == instrument.id
                    && fill.account_id == emitter.account_id()
                    && fill.venue_order_id == venue_id
                    && fill.order_side == context.identity.order_side
                    && fill.commission.currency == Currency::USD()
                    && fill.commission.as_decimal() >= Decimal::ZERO
                    && fill.ts_event >= ts_accepted
                    && fill.ts_event <= ts_last,
                "private fill identity or fee mismatch"
            );

            if self.mismatched_fill_notice(fill) {
                continue;
            }

            let effective_trades = effective_trades.get_or_insert_with(|| {
                order
                    .trade_ids()
                    .into_iter()
                    .copied()
                    .collect::<HashSet<_>>()
            });

            if !effective_trades.contains(&fill.trade_id) {
                filled = filled
                    .checked_add(fill.last_qty.as_decimal())
                    .context("private order fill count overflow")?;
            }

            fresh_fills.push(fill);
        }

        let incomplete_fills = filled < source.fill_count_fp.0;
        anyhow::ensure!(
            !incomplete_fills
                || !order.strategy_id().is_external()
                    && !fresh_fills.is_empty()
                    && filled < order.quantity().as_decimal(),
            IncompleteFillCoverage
        );
        let original = order.clone();
        let mut before = Vec::new();
        let mut fresh = Vec::new();
        let mut after = Vec::new();

        if !order.is_closed() && order.venue_order_id().is_none() {
            let accepted = OrderAccepted::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id,
                id,
                venue_id,
                emitter.account_id(),
                UUID4::new(),
                ts_accepted,
                ts_init,
                false,
                None,
            );

            let event = OrderEventAny::Accepted(accepted);
            order.apply(event.clone())?;
            before.push(event);
        }

        if !incomplete_fills
            && let Some((quantity, price)) =
                self.recovery_terms(&order, source, instrument, ts_last, mapped)?
        {
            let update = OrderUpdated::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id,
                id,
                quantity,
                UUID4::new(),
                ts_last,
                ts_init,
                true,
                Some(venue_id),
                Some(emitter.account_id()),
                Some(price),
                None,
                None,
                false,
                self.mutations
                    .get(&id)
                    .filter(|pending| pending.matches_update(quantity, price))
                    .map(|pending| pending.causation_id),
            );

            let event = OrderEventAny::Updated(update);
            order.apply(event.clone())?;
            before.push(event);
        }

        let before_status = order.status();
        let before_filled = order.filled_qty();

        if let Some(mut effective_trades) = effective_trades {
            for fill in fresh_fills {
                if effective_trades.contains(&fill.trade_id) {
                    fresh.push((None, fills.accounting(fill)));
                    continue;
                }

                let filled = OrderFilled::new(
                    order.trader_id(),
                    order.strategy_id(),
                    instrument.id,
                    id,
                    venue_id,
                    emitter.account_id(),
                    fill.trade_id,
                    context.identity.order_side,
                    context.identity.order_type,
                    fill.last_qty,
                    fill.last_px,
                    Currency::USD(),
                    fill.liquidity_side,
                    UUID4::new(),
                    fill.ts_event,
                    ts_init,
                    false,
                    None,
                    Some(fill.commission),
                    None,
                    None,
                );

                let event = OrderEventAny::Filled(filled);
                order.apply(event.clone())?;
                effective_trades.insert(fill.trade_id);
                fresh.push((Some(event), fill.clone()));
            }
        }

        let filled = order.filled_qty().as_decimal();
        anyhow::ensure!(
            incomplete_fills || filled >= source.fill_count_fp.0,
            IncompleteFillCoverage
        );
        anyhow::ensure!(
            filled <= source.fill_count_fp.0,
            "private order fills exceed the venue filled quantity"
        );

        if mapped
            && !incomplete_fills
            && source.status == VenueStatus::Canceled
            && !held
            && self.order_is_current(&order, source, ts_last)
        {
            let canceled = OrderCanceled::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id,
                id,
                UUID4::new(),
                ts_last,
                ts_init,
                false,
                Some(venue_id),
                Some(emitter.account_id()),
                None,
                self.mutations
                    .get(&id)
                    .filter(|pending| pending.matches_cancel())
                    .map(|pending| pending.causation_id),
            );

            let event = OrderEventAny::Canceled(canceled);
            order.apply(event.clone())?;
            after.push(event);
        }

        let external = order
            .strategy_id()
            .is_external()
            .then(|| external_report(source, &order, held, instrument, emitter, ts_init))
            .transpose()?;

        let external_before = external
            .as_ref()
            .filter(|_| !before.is_empty())
            .map(|report| {
                let mut report = report.clone();
                report.order_status = before_status;
                report.filled_qty = before_filled;
                report
            });

        let source_ts = if incomplete_fills {
            fresh
                .iter()
                .map(|(_, fill)| fill.ts_event)
                .max()
                .unwrap_or(ts_accepted)
        } else {
            ts_last
        };

        Ok(Some(OrderPlan {
            original,
            result: order,
            venue_id,
            before,
            fresh,
            after,
            external,
            external_before,
            source_ts,
            mapped,
            incomplete_fills,
        }))
    }

    fn recovery_terms(
        &self,
        order: &OrderAny,
        source: &VenueOrder,
        instrument: &BinaryOption,
        ts_last: UnixNanos,
        mapped: bool,
    ) -> anyhow::Result<Option<(Quantity, Price)>> {
        reports::quantity(source.fill_count_fp, instrument.size_precision)?;
        reports::quantity(source.remaining_count_fp, instrument.size_precision)?;
        let qty = source
            .fill_count_fp
            .0
            .checked_add(source.remaining_count_fp.0)
            .context("private order count overflow")?;
        let price =
            crate::data::parse::price(source.yes_price_dollars, instrument.price_precision)?;

        let (qty, price) = if mapped {
            (qty, price)
        } else {
            let known_qty = order.quantity().as_decimal();

            let increase_pending = order.has_pending_update_command()
                || self
                    .mutations
                    .get(&order.client_order_id())
                    .is_some_and(|pending| {
                        pending.dispatched
                            && pending.terms.is_some_and(|(qty, _)| qty > order.quantity())
                    });

            anyhow::ensure!(
                source.remaining_count_fp.0 > Decimal::ZERO
                    || source.fill_count_fp.0 <= known_qty
                        && !(increase_pending && source.fill_count_fp.0 == known_qty),
                "Kalshi fills require authoritative order quantity"
            );

            let qty = if source.remaining_count_fp.0 > Decimal::ZERO {
                qty.max(known_qty)
            } else {
                known_qty
            };

            anyhow::ensure!(
                qty == known_qty
                    || !order.has_pending_update_command()
                        && !order.has_pending_cancel_command()
                        && !self.mutations.contains_key(&order.client_order_id()),
                "Kalshi fills require authoritative order quantity"
            );

            (qty, order.price().context("owned limit order lacks price")?)
        };

        if (mapped && source.status == VenueStatus::Canceled)
            || !self.order_is_current(order, source, ts_last)
            || order.quantity().as_decimal() == qty && order.price() == Some(price)
        {
            return Ok(None);
        }

        let quantity = Quantity::from_decimal_dp(qty, instrument.size_precision)?;
        Ok(Some((quantity, price)))
    }

    pub(super) fn recovery_order(
        &self,
        source: &VenueOrder,
        instrument: &BinaryOption,
        emitter: &ExecutionEventEmitter,
        ts_init: UnixNanos,
    ) -> anyhow::Result<Option<OrderAny>> {
        if let Some(order) = self.source_order(source)? {
            return Ok(Some(order));
        }

        // Resting totals are authoritative from their filled and remaining counts
        if source.fill_count_fp.0.is_zero() && source.status != VenueStatus::Resting {
            return Ok(None);
        }

        let Some(report) = reports::order(source, instrument, emitter.account_id(), None, ts_init)?
        else {
            return Ok(None);
        };

        let client_order_id = report
            .client_order_id
            .unwrap_or_else(|| ClientOrderId::from(report.venue_order_id.as_str()));

        let order_ts_init = if source.fill_count_fp.0.is_zero() {
            ts_init
        } else {
            report.ts_accepted
        };

        let order = LimitOrder::new_checked(
            emitter.trader_id(),
            StrategyId::external(),
            instrument.id,
            client_order_id,
            report.order_side.context("recovered order lacks side")?,
            report.quantity,
            report.price.context("recovered order lacks price")?,
            report.time_in_force,
            report.expire_time,
            report.post_only,
            report.reduce_only,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            UUID4::new(),
            order_ts_init,
        )?;
        Ok(Some(OrderAny::Limit(order)))
    }

    fn check_settled_order(
        &self,
        source: &VenueOrder,
        fills: &[FillReport],
        order: &OrderAny,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<()> {
        let id = order.client_order_id();

        let blocked = self
            .barrier
            .lock()
            .expect("settlement barrier lock")
            .block_if_sealed(instrument_id, || {
                source.fill_count_fp.0 > order.filled_qty().as_decimal()
                    || fills
                        .iter()
                        .any(|fill| !self.fill_accounted(id, fill.trade_id))
            });

        anyhow::ensure!(!blocked, "unapplied execution evidence after settlement");

        Ok(())
    }

    pub(super) fn report_covered(
        &self,
        id: ClientOrderId,
        trade: Option<TradeId>,
        filled: Decimal,
    ) -> bool {
        self.orders.get(&id).is_some_and(|context| {
            context.order.filled_qty().as_decimal() >= filled
                && trade.is_none_or(|trade| context.accounted.contains(&trade))
        })
    }

    pub(super) fn compare_recovery_fills<'a>(
        &mut self,
        client_order_id: ClientOrderId,
        events: impl Iterator<Item = &'a OrderEventAny>,
        reports: &'a [FillReport],
    ) -> RecoveryFills<'a> {
        let fills = RecoveryFills::new(client_order_id, events, reports);
        for report in reports {
            if let Some(recorded) = fills.matching(report) {
                self.log_fill_mismatch(recorded, report);
            }
        }
        fills
    }

    fn log_fill_mismatch(&mut self, recorded: &OrderFilled, report: &FillReport) {
        if self
            .logged_fill_mismatches
            .as_ref()
            .is_some_and(|logged| logged.contains(&report.trade_id))
        {
            return;
        }

        if recorded.last_qty == report.last_qty
            && recorded.last_px == report.last_px
            && recorded.commission == Some(report.commission)
            && recorded.liquidity_side == report.liquidity_side
            && recorded.ts_event == report.ts_event
        {
            return;
        }

        if self
            .logged_fill_mismatches
            .get_or_insert_with(FifoCache::new)
            .insert(report.trade_id)
        {
            log::error!(
                "Kalshi repeated execution mismatch account_id={} instrument_id={} \
                 client_order_id={} venue_order_id={} trade_id={} order_side={} \
                 recorded[last_qty={} last_px={} commission={:?} liquidity_side={} ts_event_ns={}] \
                 received[last_qty={} last_px={} commission={} liquidity_side={} ts_event_ns={}]",
                report.account_id.as_str().escape_debug(),
                report.instrument_id,
                recorded.client_order_id.as_str().escape_debug(),
                report.venue_order_id.as_str().escape_debug(),
                report.trade_id.as_str().escape_debug(),
                report.order_side,
                recorded.last_qty,
                recorded.last_px,
                recorded.commission,
                recorded.liquidity_side,
                recorded.ts_event.as_u64(),
                report.last_qty,
                report.last_px,
                report.commission,
                report.liquidity_side,
                report.ts_event.as_u64(),
            );
        }
    }

    pub(super) fn admit_reports(
        &mut self,
        cache: &Cache,
        orders: &[OrderStatusReport],
        fills: &[FillReport],
        omissions: Option<(&HashSet<VenueOrderId>, UnixNanos)>,
    ) -> anyhow::Result<()> {
        self.observe_fill_reports(cache, fills, omissions.map(|(omitted, _)| omitted))?;
        self.admit_checked_reports(cache, orders, fills, omissions)
    }

    pub(super) fn observe_fill_reports(
        &mut self,
        cache: &Cache,
        fills: &[FillReport],
        omitted: Option<&HashSet<VenueOrderId>>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            !fills.iter().any(|fill| self.mismatched_fill_notice(fill)),
            "REST fill report conflicts with a pending Kalshi fill notice"
        );

        let mut orders = HashMap::new();
        let reports: Vec<_> = fills
            .iter()
            .filter(|report| !omitted.is_some_and(|ids| ids.contains(&report.venue_order_id)))
            .filter_map(|report| {
                let id = report
                    .client_order_id
                    .or_else(|| cache.client_order_id(&report.venue_order_id).copied())?;
                orders.entry(id).or_insert_with(|| cache.order_ref(&id));
                Some((id, report))
            })
            .collect();

        let recorded: HashMap<_, _> = orders
            .iter()
            .filter_map(|(&id, order)| {
                let order = order.as_ref()?;
                Some((id, RecordedFills::new(id, order.events_ref().iter())))
            })
            .collect();

        for (id, report) in reports {
            if let Some(recorded) = recorded.get(&id).and_then(|fills| fills.matching(report)) {
                self.log_fill_mismatch(recorded, report);
            }
        }
        Ok(())
    }

    pub(super) fn admit_checked_reports(
        &mut self,
        cache: &Cache,
        orders: &[OrderStatusReport],
        fills: &[FillReport],
        omissions: Option<(&HashSet<VenueOrderId>, UnixNanos)>,
    ) -> anyhow::Result<()> {
        let barrier = Arc::clone(&self.barrier);
        let mut barrier = barrier.lock().expect("settlement barrier lock");
        let mut changed = false;

        if let Some((omitted, through)) = omissions {
            self.check_report_omissions(cache, &mut barrier, orders, fills, omitted, through)?;
        }

        for report in orders {
            if !self.check_order_report(cache, &mut barrier, report)? {
                self.start = self.start.min(report.ts_accepted);
                barrier.admit_order(report);

                self.record_report_admission(&mut barrier, &mut changed);
            }

            if !omissions.is_some_and(|(omitted, _)| omitted.contains(&report.venue_order_id)) {
                let client = report
                    .client_order_id
                    .or_else(|| cache.client_order_id(&report.venue_order_id).copied());
                self.observe_affirmative_order(
                    client.as_ref().map(ClientOrderId::as_str),
                    Some(report.venue_order_id.as_str()),
                );
            }
        }

        for report in fills {
            if omissions.is_some_and(|(omitted, _)| omitted.contains(&report.venue_order_id)) {
                continue;
            }

            if !self.check_fill_report(cache, &mut barrier, report)? {
                barrier.admit_fill(report);
                self.start = self.start.min(report.ts_event);

                self.record_report_admission(&mut barrier, &mut changed);
            }

            let client = report
                .client_order_id
                .or_else(|| cache.client_order_id(&report.venue_order_id).copied());
            self.observe_affirmative_order(
                client.as_ref().map(ClientOrderId::as_str),
                Some(report.venue_order_id.as_str()),
            );
        }

        Ok(())
    }

    fn record_report_admission(&mut self, barrier: &mut SettlementBarrier, changed: &mut bool) {
        if *changed {
            return;
        }

        *changed = true;
        self.session = UUID4::new().to_string();
        self.epoch = None;
        barrier.invalidate(&self.session);
        self.reports_admitted = true;
    }

    fn check_report_omissions(
        &self,
        cache: &Cache,
        barrier: &mut SettlementBarrier,
        orders: &[OrderStatusReport],
        fills: &[FillReport],
        omitted: &HashSet<VenueOrderId>,
        through: UnixNanos,
    ) -> anyhow::Result<()> {
        let mut rewinds = false;

        for report in fills {
            let received = self.check_fill_report(cache, barrier, report)?;
            rewinds |= !omitted.contains(&report.venue_order_id)
                && !received
                && report.ts_event <= through;
        }

        // Keep omitted orders outside the private window after admitting retained reports
        anyhow::ensure!(
            !rewinds
                && barrier.recovery_start(self.start, self.start) > through
                && orders.iter().all(|report| report.ts_accepted > through
                    || Self::order_report_received(cache, report)),
            RecoveryContextError::Order
        );
        Ok(())
    }

    fn order_report_received(cache: &Cache, report: &OrderStatusReport) -> bool {
        report
            .client_order_id
            .and_then(|id| cache.order_ref(&id))
            .is_some_and(|order| order.filled_qty() >= report.filled_qty)
    }

    fn check_order_report(
        &self,
        cache: &Cache,
        barrier: &mut SettlementBarrier,
        report: &OrderStatusReport,
    ) -> anyhow::Result<bool> {
        let received = Self::order_report_received(cache, report);
        let covered = report
            .client_order_id
            .is_some_and(|id| self.report_covered(id, None, report.filled_qty.as_decimal()));

        if !received
            && (cache.instrument_close(&report.instrument_id).is_some()
                || barrier.sealed(report.instrument_id) && !covered)
        {
            barrier.block();
            anyhow::bail!("unapplied order report after settlement");
        }

        Ok(received)
    }

    fn check_fill_report(
        &self,
        cache: &Cache,
        barrier: &mut SettlementBarrier,
        report: &FillReport,
    ) -> anyhow::Result<bool> {
        let id = report
            .client_order_id
            .or_else(|| cache.client_order_id(&report.venue_order_id).copied());
        let received = id
            .and_then(|id| cache.order_ref(&id))
            .is_some_and(|order| order.trade_ids().contains(&&report.trade_id));
        let covered =
            id.is_some_and(|id| self.report_covered(id, Some(report.trade_id), Decimal::ZERO));

        if !received
            && (cache.instrument_close(&report.instrument_id).is_some()
                || barrier.sealed(report.instrument_id) && !covered)
        {
            barrier.block();
            anyhow::bail!("unapplied fill report after settlement");
        }

        Ok(received)
    }

    fn order_is_stale(
        &self,
        source: &VenueOrder,
        fills: &[FillReport],
        order: &OrderAny,
        ts_last: UnixNanos,
    ) -> bool {
        if terminal_progress(order, source) {
            return false;
        }

        let id = order.client_order_id();

        let Some(context) = self.orders.get(&id) else {
            return false;
        };

        let source_ts = context.source_ts.max(order.ts_last());

        ts_last < source_ts
            && source.fill_count_fp.0 <= order.filled_qty().as_decimal()
            && fills
                .iter()
                .all(|fill| self.fill_accounted(id, fill.trade_id))
    }

    // A canceled order stays open until REST shows the fills notified for it
    fn order_awaits_fills(
        &self,
        venue_id: VenueOrderId,
        source: &VenueOrder,
        fills: &[FillReport],
    ) -> bool {
        let order = self.bound_order(venue_id);
        self.notices_orders
            .get(&venue_id)
            .is_some_and(|notice| notice.filled > source.fill_count_fp.0)
            || self.notices_fills.iter().any(|(id, notice)| {
                notice.order == Some(venue_id)
                    && !order.is_some_and(|order| notice.is_accounted(id, order))
                    && fills.iter().all(|fill| fill.trade_id != *id)
            })
    }

    fn order_is_current(&self, order: &OrderAny, source: &VenueOrder, ts_last: UnixNanos) -> bool {
        let source_ts = self
            .orders
            .get(&order.client_order_id())
            .map_or(order.ts_last(), |context| {
                context.source_ts.max(order.ts_last())
            });

        !order.is_closed() && (ts_last >= source_ts || terminal_progress(order, source))
    }

    fn fill_accounted(&self, id: ClientOrderId, trade_id: TradeId) -> bool {
        self.fills.contains(&trade_id)
            || self
                .orders
                .get(&id)
                .is_some_and(|context| context.accounted.contains(&trade_id))
    }

    pub(super) fn openings(
        &self,
        plans: &[OrderPlan],
        positions: &[MarketPosition],
        settlements: &[Settlement],
    ) -> anyhow::Result<HashMap<InstrumentId, Decimal>> {
        let mut openings = self.positions.clone();
        let mut deltas = HashMap::new();
        for (_, fill) in plans.iter().flat_map(|plan| &plan.fresh) {
            let delta: &mut Decimal = deltas.entry(fill.instrument_id).or_insert(Decimal::ZERO);
            *delta = delta
                .checked_add(signed_qty(fill))
                .context("initial position delta overflow")?;
        }

        for position in positions {
            let id = crate::common::parse::parse_instrument_id(&position.ticker)?;
            let delta = deltas.remove(&id).unwrap_or(Decimal::ZERO);
            openings.insert(id, self.opening(id, position.position_fp.0, delta)?);
        }

        for settlement in settlements {
            let id = &settlement.instrument_id;
            let delta = deltas.remove(id).unwrap_or(Decimal::ZERO);
            if let Some(net) = settlement.net {
                openings.insert(*id, self.opening(*id, net, delta)?);
            } else {
                anyhow::ensure!(
                    openings.contains_key(id),
                    "settlement lacks cached opening authority"
                );
            }
        }

        anyhow::ensure!(deltas.is_empty(), "fills lack explicit position coverage");
        Ok(openings)
    }

    fn opening(&self, id: InstrumentId, net: Decimal, delta: Decimal) -> anyhow::Result<Decimal> {
        let opening = net
            .checked_sub(delta)
            .context("initial position overflow")?;

        let prior = self.positions.get(&id);
        if !prior.map_or(opening.is_zero(), |prior| *prior == opening) {
            if prior.is_none() || !self.positions_ts.contains_key(&id) {
                return Err(RecoveryContextError::Position.into());
            }

            anyhow::bail!("position cycle lacks cached opening authority");
        }

        Ok(opening)
    }

    pub(super) fn check_amendments(&self, plans: &[OrderPlan]) -> anyhow::Result<()> {
        anyhow::ensure!(
            plans.iter().all(|plan| plan.mapped),
            "Kalshi order classification remains unmapped"
        );
        anyhow::ensure!(
            self.mutations.iter().all(|(id, pending)| {
                !pending.dispatched
                    || plans.iter().any(|plan| {
                        plan.result.client_order_id() == *id
                            && pending.covered(&plan.result, plan.source_ts)
                    })
            }),
            "Kalshi change lacks definitive order evidence"
        );
        anyhow::ensure!(
            self.orders.values().all(|context| {
                context.order.status() != OrderStatus::PendingUpdate
                    || plans.iter().any(|plan| {
                        plan.original.client_order_id() == context.order.client_order_id()
                            && plan.result.status() != OrderStatus::PendingUpdate
                    })
            }),
            "uncertain amendment lacks authoritative terms"
        );
        Ok(())
    }

    pub(super) fn check_settlements(
        &self,
        plans: &[OrderPlan],
        settlements: &[Settlement],
        crosses: &[CrossCandidate],
    ) -> anyhow::Result<()> {
        for settlement in settlements {
            let id = settlement.instrument_id;
            let depends_on_cross = crosses
                .iter()
                .any(|cross| self.orders[&cross.client].order.instrument_id() == id);
            let closes = |plan: &OrderPlan| !plan.incomplete_fills && plan.result.is_closed();
            let mut plans_are_closed = true;

            for plan in plans
                .iter()
                .filter(|plan| plan.result.instrument_id() == id)
            {
                anyhow::ensure!(plan.mapped, "settlement has unmapped order evidence");
                // New external orders may only appear in the plans
                plans_are_closed &= !depends_on_cross || closes(plan);
            }

            anyhow::ensure!(
                plans_are_closed
                    && self.orders.values().all(|context| {
                        let order = &context.order;
                        let client = order.client_order_id();
                        order.is_closed()
                            || order.instrument_id() != id
                            || (depends_on_cross
                                && order.status() == OrderStatus::Submitted
                                && crosses
                                    .binary_search_by(|cross| {
                                        cross.client.as_str().cmp(client.as_str())
                                    })
                                    .is_ok())
                            || plans.iter().any(|plan| {
                                plan.original.client_order_id() == client && closes(plan)
                            })
                    }),
                "settlement has unresolved orders"
            );
            self.barrier
                .lock()
                .expect("settlement barrier lock")
                .check_signature(id, settlement.value, settlement.ts_event)?;
        }

        Ok(())
    }

    pub(super) fn preview(
        &self,
        plans: &[OrderPlan],
        positions: &HashMap<InstrumentId, Decimal>,
        settlements: &[Settlement],
        crosses: &[CrossCandidate],
    ) -> anyhow::Result<HashMap<InstrumentId, Decimal>> {
        let mut positions = positions.clone();
        let mut timestamps = self.positions_ts.clone();

        for (_, _, fill) in ordered_fills(plans) {
            apply_fill(&mut positions, fill)?;
            timestamps
                .entry(fill.instrument_id)
                .and_modify(|ts| *ts = (*ts).max(fill.ts_event))
                .or_insert(fill.ts_event);
        }

        for Settlement {
            instrument_id: id,
            value,
            ts_event: timestamp,
            ..
        } in settlements
        {
            if timestamps.get(id).is_some_and(|last| *last > *timestamp) {
                let has_execution = plans
                    .iter()
                    .any(|plan| plan.result.instrument_id() == *id && plan.has_events())
                    || crosses
                        .iter()
                        .any(|cross| self.orders[&cross.client].order.instrument_id() == *id);
                anyhow::ensure!(
                    !has_execution
                        && positions.get(id).is_some_and(Decimal::is_zero)
                        && self.can_reauthorize_flat_settlement(
                            *id,
                            *value,
                            *timestamp,
                            &self.barrier.lock().expect("settlement barrier lock"),
                        ),
                    "settlement precedes collected execution evidence"
                );
            }

            apply_settlement(&mut positions, *id, *value)?;
        }

        Ok(positions)
    }

    fn can_reauthorize_flat_settlement(
        &self,
        id: InstrumentId,
        value: Decimal,
        timestamp: UnixNanos,
        barrier: &SettlementBarrier,
    ) -> bool {
        self.flat_settlements.contains(&id)
            && self.positions.get(&id).is_some_and(Decimal::is_zero)
            && !barrier.is_blocked()
            && barrier.requested().contains(&(id, value, timestamp))
    }

    // A command can change an order after its plan was built; the next pass replans it
    pub(super) fn plan_is_current(&self, plan: &OrderPlan) -> bool {
        self.orders
            .get(&plan.original.client_order_id())
            .is_none_or(|context| context.order.last_event() == plan.original.last_event())
    }

    /// Emits planned order events and applies their fills to private position state.
    ///
    /// # Errors
    ///
    /// Returns an error if an event receiver is closed or a fill lacks opening position evidence.
    pub fn apply_plans(
        &mut self,
        plans: Vec<OrderPlan>,
        emitter: &ExecutionEventEmitter,
    ) -> anyhow::Result<()> {
        let fills = ordered_fills(&plans);

        let mut positions = self.positions.clone();
        for (_, _, fill) in &fills {
            apply_fill(&mut positions, fill)?;
        }

        for plan in &plans {
            self.begin_plan(plan, emitter)?;
        }

        for (plan, event, report) in fills {
            let id = plan.original.client_order_id();
            if let Some(event) = event {
                if plan.external.is_some() {
                    emitter.try_send_execution_report(ExecutionReport::Fill(Box::new(
                        report.clone(),
                    )))?;
                } else {
                    emitter.try_send_order_event(event.clone())?;
                }

                self.orders
                    .get_mut(&id)
                    .expect("plan owns context")
                    .order
                    .apply(event.clone())?;
            }

            apply_fill(&mut self.positions, report)?;
            self.flat_settlements.remove(&report.instrument_id);
            self.orders
                .get_mut(&id)
                .expect("plan owns context")
                .accounted
                .insert(report.trade_id);
            self.positions_ts
                .entry(report.instrument_id)
                .and_modify(|ts| *ts = (*ts).max(report.ts_event))
                .or_insert(report.ts_event);
            self.fills.add(report.trade_id);
        }

        for plan in plans {
            self.finish_plan(plan, emitter)?;
        }

        Ok(())
    }

    fn begin_plan(
        &mut self,
        plan: &OrderPlan,
        emitter: &ExecutionEventEmitter,
    ) -> anyhow::Result<()> {
        let id = plan.original.client_order_id();
        if plan.has_events() {
            self.barrier
                .lock()
                .expect("settlement barrier lock")
                .receipt(&plan.result);
        }

        self.bind_order(plan.venue_id, id);
        self.single_creates.remove(&id);

        let context = self
            .orders
            .entry(id)
            .and_modify(|context| context.order = plan.original.clone())
            .or_insert_with(|| PrivateOrder {
                order: plan.original.clone(),
                accounted: HashSet::new(),
                source_ts: plan.source_ts,
            });

        if let Some(report) = &plan.external_before {
            emitter.try_send_execution_report(ExecutionReport::OrderWithFills(
                Box::new(report.clone()),
                Vec::new(),
            ))?;
        }

        for event in &plan.before {
            if plan.external.is_none() {
                emitter.try_send_order_event(event.clone())?;
            }

            context.order.apply(event.clone())?;
        }

        Ok(())
    }

    fn finish_plan(
        &mut self,
        plan: OrderPlan,
        emitter: &ExecutionEventEmitter,
    ) -> anyhow::Result<()> {
        let id = plan.original.client_order_id();
        let authoritative = plan.mapped && !plan.incomplete_fills;

        if authoritative
            && self.mutations.get(&id).is_some_and(|pending| {
                pending.dispatched && pending.covered(&plan.result, plan.source_ts)
            })
        {
            self.mutations.remove(&id);
        }

        let external = plan.external.is_some();

        if let Some(report) = plan.external {
            emitter.try_send_execution_report(ExecutionReport::OrderWithFills(
                Box::new(report),
                Vec::new(),
            ))?;
        }

        let context = self.orders.get_mut(&id).expect("plan owns context");

        for event in plan.after {
            if !external {
                emitter.try_send_order_event(event.clone())?;
            }

            context.order.apply(event)?;
        }

        if authoritative {
            context.source_ts = context.source_ts.max(plan.source_ts);
        }

        if authoritative && plan.result.is_closed() {
            self.ledger.release(id);
        }

        Ok(())
    }

    pub(super) fn apply_position(
        &mut self,
        report: PositionStatusReport,
        emitter: &ExecutionEventEmitter,
    ) -> anyhow::Result<()> {
        let id = report.instrument_id;
        let timestamp = report.ts_last;
        let flat = report.signed_decimal_qty.is_zero();
        emitter.try_send_execution_report(ExecutionReport::Position(Box::new(report)))?;

        if !flat {
            self.flat_settlements.remove(&id);
        }

        self.positions_ts
            .entry(id)
            .and_modify(|last| *last = (*last).max(timestamp))
            .or_insert(timestamp);
        Ok(())
    }

    pub(super) fn settle(
        &mut self,
        instrument: &BinaryOption,
        value: Decimal,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
        emitter: &ExecutionEventEmitter,
        barrier: &mut SettlementBarrier,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            value >= Decimal::ZERO && value <= Decimal::ONE,
            "invalid settlement value"
        );
        anyhow::ensure!(
            self.positions_ts
                .get(&instrument.id)
                .is_none_or(|last| *last <= ts_event)
                || self.can_reauthorize_flat_settlement(instrument.id, value, ts_event, barrier),
            "settlement precedes collected execution evidence"
        );
        anyhow::ensure!(
            self.orders.values().all(|context| context.order.is_closed()
                || context.order.instrument_id() != instrument.id),
            "settlement has unresolved orders"
        );
        let exposure = self
            .positions
            .get(&instrument.id)
            .copied()
            .unwrap_or(Decimal::ZERO);
        let was_sealed = barrier.sealed(instrument.id);
        barrier.prepare(instrument.id, value, ts_event, exposure)?;
        let mut positions = self.positions.clone();
        if !apply_settlement(&mut positions, instrument.id, value)? {
            // The first preparation owns the barrier's exposure for this signature
            if !was_sealed {
                self.flat_settlements.insert(instrument.id);
            }

            return Ok(());
        }

        let report = PositionStatusReport::new(
            emitter.account_id(),
            instrument.id,
            PositionSide::Flat,
            Quantity::zero(instrument.size_precision),
            ts_event,
            ts_init,
            None,
            None,
            None,
        );

        emitter.try_send_execution_report(ExecutionReport::Position(Box::new(report)))?;
        self.positions = positions;
        self.positions_ts.insert(instrument.id, ts_event);
        Ok(())
    }
}

fn terminal_progress(order: &OrderAny, source: &VenueOrder) -> bool {
    !order.is_closed()
        && matches!(order.time_in_force(), TimeInForce::Ioc | TimeInForce::Fok)
        && source.client_order_id == order.client_order_id().as_str()
        && matches!(source.status, VenueStatus::Canceled | VenueStatus::Executed)
        && source.fill_count_fp.0 >= order.filled_qty().as_decimal()
}

pub(super) type RecoverySources = HashSet<String>;

#[derive(Debug, Default)]
pub(super) struct RecoveryNotices {
    received: bool,
    positions: HashSet<InstrumentId>,
}

impl RecoveryNotices {
    pub(super) fn record(&mut self, message: &KalshiWsMessage) -> anyhow::Result<()> {
        self.received = true;

        if let KalshiWsMessage::MarketPosition(data) = message {
            let ticker = data.msg["market_ticker"]
                .as_str()
                .context("private position notification lacks market identity")?;
            self.positions.insert(parse_instrument_id(ticker)?);
        }

        Ok(())
    }

    pub(super) fn received(&self) -> bool {
        self.received
    }
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct RecoveryOrderTerms {
    ticker: String,
    client_order_id: String,
    book_side: BookSide,
    outcome_side: OutcomeSide,
    status: VenueStatus,
    fill_count_fp: FixedPoint,
    remaining_count_fp: FixedPoint,
    yes_price_dollars: FixedPoint,
    last_updated_ts_ms: Option<u64>,
}

impl RecoveryOrderTerms {
    fn matches_cross(&self, order: &impl Order) -> bool {
        self.client_order_id == order.client_order_id().as_str()
            && parse_instrument_id(&self.ticker).ok() == Some(order.instrument_id())
            && reports::direction(self.book_side, self.outcome_side).ok()
                == Some(order.order_side())
            && order
                .price()
                .is_some_and(|price| self.yes_price_dollars.0 == price.as_decimal())
            && self.status == VenueStatus::Canceled
            && self.fill_count_fp.0.is_zero()
            && self.remaining_count_fp.0.is_zero()
    }

    fn covered_by(
        &self,
        order: &VenueOrder,
        confirmed_at: Option<UnixNanos>,
    ) -> anyhow::Result<bool> {
        if order.fill_count_fp.0 < self.fill_count_fp.0
            || self.ticker != order.ticker
            || reports::direction(self.book_side, self.outcome_side)?
                != reports::direction(order.book_side, order.outcome_side)?
        {
            return Ok(false);
        }

        if let Some(confirmed) = confirmed_at
            && timestamp(&order.last_update_time)? > confirmed
        {
            return Ok(true);
        }

        // Kalshi truncates the WebSocket timestamp to milliseconds
        if let Some(updated) = self.last_updated_ts_ms {
            match timestamp(&order.last_update_time)?
                .as_millis()
                .cmp(&updated)
            {
                Ordering::Less => return Ok(false),
                Ordering::Greater => return Ok(true),
                Ordering::Equal => {}
            }
        }

        let has_open_terms = matches!(self.status, VenueStatus::Resting | VenueStatus::Unknown);
        if has_open_terms && matches!(order.status, VenueStatus::Canceled | VenueStatus::Executed) {
            return Ok(order.remaining_count_fp.0.is_zero());
        }

        if self.client_order_id != order.client_order_id {
            return Ok(false);
        }

        if !has_open_terms {
            return Ok(self.status == order.status && self.fill_count_fp == order.fill_count_fp);
        }

        let quantity = self.fill_count_fp.0.checked_add(self.remaining_count_fp.0);
        let order_quantity = order
            .fill_count_fp
            .0
            .checked_add(order.remaining_count_fp.0);

        Ok(
            matches!(order.status, VenueStatus::Resting | VenueStatus::Unknown)
                && self.yes_price_dollars == order.yes_price_dollars
                && quantity.is_some_and(|quantity| Some(quantity) == order_quantity),
        )
    }
}

#[derive(Clone, Copy, Debug)]
struct FillNotice {
    instrument: Option<InstrumentId>,
    order: Option<VenueOrderId>,
    disputed_order: Option<VenueOrderId>,
    ts_event: UnixNanos,
    sequence: u64,
}

impl FillNotice {
    fn is_accounted(&self, id: &TradeId, order: &PrivateOrder) -> bool {
        self.order == order.order.venue_order_id()
            && self
                .instrument
                .is_none_or(|id| id == order.order.instrument_id())
            && order.accounted.contains(id)
    }
}

#[derive(Debug)]
pub(super) struct StartupCash {
    started_at: UnixNanos,
    latest_fill_ts: UnixNanos,
}

impl StartupCash {
    pub(super) fn new(started_at: UnixNanos) -> Self {
        Self {
            started_at,
            latest_fill_ts: UnixNanos::default(),
        }
    }

    pub(super) fn covers(&self, balance_seconds: u64) -> bool {
        balance_seconds >= self.latest_fill_ts.as_seconds()
    }
}

#[derive(Debug, Default)]
struct OrderNotice {
    instrument: Option<InstrumentId>,
    post_only_cross_client: Option<ClientOrderId>,
    complete_cross: bool,
    client: Option<ClientOrderId>,
    filled: Decimal,
    updated: Option<UnixNanos>,
    confirmed_at: Option<UnixNanos>,
    partial: PartialOrderNotice,
    terms: Vec<PendingOrderTerms>,
    sequence: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct PartialOrderNotice {
    updated: Option<UnixNanos>,
    unversioned: bool,
}

impl OrderNotice {
    fn covered_by_post_only_rejection(&self, context: &PrivateOrder) -> bool {
        let order = &context.order;
        self.matches_post_only_cross(context)
            && order.status() == OrderStatus::Rejected
            && matches!(order.last_event(), OrderEventAny::Rejected(event)
                if event.due_post_only && !event.reconciliation
                    && event.client_order_id == order.client_order_id()
                    && event.instrument_id == order.instrument_id()
                    && Some(event.account_id) == order.account_id())
    }

    fn matches_post_only_cross(&self, context: &PrivateOrder) -> bool {
        let OrderAny::Limit(order) = &context.order else {
            return false;
        };

        !self.terms.is_empty()
            && self.filled.is_zero()
            && self.partial.updated.is_none()
            && !self.partial.unversioned
            && !order.strategy_id().is_external()
            && order.is_post_only()
            && order.venue_order_id().is_none()
            && context.accounted.is_empty()
            && order.filled_qty().is_zero()
            && self
                .terms
                .iter()
                .all(|terms| terms.observed.matches_cross(order))
    }

    fn retain_terms(
        &mut self,
        value: &serde_json::Value,
        updated: Option<UnixNanos>,
        required: bool,
    ) -> anyhow::Result<()> {
        let observed = match RecoveryOrderTerms::deserialize(value) {
            Ok(terms) => terms,
            Err(e) => {
                self.retain_partial(updated);

                return if required { Err(e.into()) } else { Ok(()) };
            }
        };

        if let Some(index) = self
            .terms
            .iter()
            .position(|terms| terms.observed == observed)
        {
            // An unversioned repeat can be a new update after an intervening change
            self.terms.remove(index);
        }

        self.terms.push(PendingOrderTerms {
            after_partial: self.partial,
            observed,
            confirmed_at: None,
        });

        Ok(())
    }

    fn retain_partial(&mut self, updated: Option<UnixNanos>) {
        self.post_only_cross_client = None;
        self.complete_cross = false;
        self.partial.updated = self.partial.updated.max(updated);
        self.partial.unversioned |= updated.is_none();
    }

    fn check(&mut self, order: &VenueOrder) -> anyhow::Result<()> {
        let terms = self.check_terms(order);
        anyhow::ensure!(
            order.fill_count_fp.0 >= self.filled,
            "REST order does not yet cover notified fills"
        );

        if let Some(updated) = self.updated {
            anyhow::ensure!(
                timestamp(&order.last_update_time)? >= updated,
                "REST order does not yet cover notified update time"
            );
        }

        terms
    }

    fn check_terms(&mut self, order: &VenueOrder) -> anyhow::Result<()> {
        if self.terms.is_empty() {
            return Ok(());
        }

        let version = matches!(order.last_update_time, Field::Value(_))
            .then(|| timestamp(&order.last_update_time))
            .transpose()?;
        anyhow::ensure!(
            version >= self.confirmed_at,
            "REST order does not yet cover notified update time"
        );

        // A matching row can predate a conflicting earlier notice
        for terms in &mut self.terms {
            if let Some(partial) = terms.after_partial.updated
                && matches!(order.status, VenueStatus::Resting | VenueStatus::Unknown)
            {
                anyhow::ensure!(
                    version.is_some_and(|version| version.as_millis() > partial.as_millis()),
                    "REST order does not yet cover notified order terms"
                );
            }

            anyhow::ensure!(
                terms.observed.covered_by(order, terms.confirmed_at)?,
                "REST order does not yet cover notified order terms"
            );

            // An unversioned gap prevents a match from dating the observed terms
            if !terms.after_partial.unversioned {
                terms.confirmed_at = terms.confirmed_at.or(version);
                self.confirmed_at = self.confirmed_at.max(version);
            }
        }

        Ok(())
    }
}

#[derive(Debug)]
struct PendingOrderTerms {
    observed: RecoveryOrderTerms,
    confirmed_at: Option<UnixNanos>,
    after_partial: PartialOrderNotice,
}

#[derive(Debug, Default)]
pub(super) struct PositionNotice {
    volume: Decimal,
    economics: Option<PositionEconomics>,
    sequence: u64,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum RecoveryContextError {
    #[error(
        "KALSHI_ORDER_CONTEXT_REQUIRED: filled quantity lacks command metadata; restore persisted orders"
    )]
    Order,
    #[error(
        "KALSHI_OPENING_CONTEXT_REQUIRED: position cycle lacks cached opening authority; restore complete cached orders and positions"
    )]
    Position,
}

#[derive(Debug, thiserror::Error)]
#[error("private order fill coverage is incomplete")]
pub(super) struct IncompleteFillCoverage;

#[derive(Debug, Deserialize)]
struct PositionEconomics {
    position_fp: FixedPoint,
    realized_pnl_dollars: FixedPoint,
    fees_paid_dollars: FixedPoint,
}

pub(super) struct Settlement {
    pub(super) instrument_id: InstrumentId,
    pub(super) value: Decimal,
    pub(super) ts_event: UnixNanos,
    pub(super) net: Option<Decimal>,
}

#[derive(Clone, Debug)]
pub(super) struct PrivateOrder {
    pub(super) order: OrderAny,
    accounted: HashSet<TradeId>,
    source_ts: UnixNanos,
}

/// Planned order events for one venue order, before they are emitted.
#[derive(Debug)]
pub struct OrderPlan {
    original: OrderAny,
    result: OrderAny,
    venue_id: VenueOrderId,
    before: Vec<OrderEventAny>,
    fresh: Vec<(Option<OrderEventAny>, FillReport)>,
    after: Vec<OrderEventAny>,
    external: Option<OrderStatusReport>,
    external_before: Option<OrderStatusReport>,
    source_ts: UnixNanos,
    pub(super) mapped: bool,
    pub(super) incomplete_fills: bool,
}

impl OrderPlan {
    pub(super) fn hold_terms(&self) -> (Decimal, Decimal) {
        (
            self.result.leaves_qty().as_decimal(),
            self.result
                .price()
                .expect("planned order is a limit order")
                .as_decimal(),
        )
    }

    pub(super) fn is_open(&self) -> bool {
        !self.result.is_closed()
    }

    pub(super) fn has_events(&self) -> bool {
        !self.before.is_empty() || !self.fresh.is_empty() || !self.after.is_empty()
    }
}

fn notice_ts(value: &serde_json::Value, key: &str, nanos: u64) -> Option<UnixNanos> {
    value
        .get(key)?
        .as_u64()?
        .checked_mul(nanos)
        .map(UnixNanos::from)
}

fn external_report(
    source: &VenueOrder,
    order: &OrderAny,
    held: bool,
    instrument: &BinaryOption,
    emitter: &ExecutionEventEmitter,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderStatusReport> {
    // A held cancellation reports the order as still resting
    let open = (held && !order.is_closed()).then(|| VenueOrder {
        status: VenueStatus::Resting,
        remaining_count_fp: FixedPoint(order.leaves_qty().as_decimal()),
        ..source.clone()
    });

    reports::order(
        open.as_ref().unwrap_or(source),
        instrument,
        emitter.account_id(),
        Some(order),
        ts_init,
    )?
    .context("external Kalshi order metadata is incomplete")
}

pub(super) fn account_session(account: &AccountState) -> Option<&str> {
    account.info.as_ref()?.get(SESSION_INFO_KEY)?.as_str()
}

fn ordered_fills(plans: &[OrderPlan]) -> Vec<(&OrderPlan, Option<&OrderEventAny>, &FillReport)> {
    let mut fills = Vec::new();

    for plan in plans {
        for (event, report) in &plan.fresh {
            fills.push((plan, event.as_ref(), report));
        }
    }

    fills.sort_by(|a, b| {
        a.2.ts_event
            .cmp(&b.2.ts_event)
            .then_with(|| a.2.trade_id.cmp(&b.2.trade_id))
    });

    fills
}

fn apply_settlement(
    positions: &mut HashMap<InstrumentId, Decimal>,
    id: InstrumentId,
    value: Decimal,
) -> anyhow::Result<bool> {
    anyhow::ensure!(
        value >= Decimal::ZERO && value <= Decimal::ONE,
        "invalid settlement value"
    );
    let net = positions
        .get(&id)
        .copied()
        .context("settlement lacks opening exposure")?;

    if net.is_zero() {
        return Ok(false);
    }

    positions.insert(id, Decimal::ZERO);
    Ok(true)
}

fn apply_fill(
    positions: &mut HashMap<InstrumentId, Decimal>,
    fill: &FillReport,
) -> anyhow::Result<()> {
    let net = positions
        .get(&fill.instrument_id)
        .copied()
        .context("fill lacks opening position authority")?;

    let next = net
        .checked_add(signed_qty(fill))
        .context("private position overflow")?;
    positions.insert(fill.instrument_id, next);
    Ok(())
}

fn signed_qty(fill: &FillReport) -> Decimal {
    match fill.order_side {
        OrderSide::Buy => fill.last_qty.as_decimal(),
        OrderSide::Sell => -fill.last_qty.as_decimal(),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use nautilus_common::messages::{DataEvent, ExecutionEvent, execution::CancelOrder};
    use nautilus_model::{
        data::{Data, InstrumentClose},
        enums::{
            AccountType, InstrumentCloseType, LiquiditySide, OrderStatus, OrderType, TimeInForce,
        },
        events::{OrderModifyDenied, OrderPendingCancel, OrderPendingUpdate, OrderSubmitted},
        identifiers::{AccountId, StrategyId},
        orders::builder::OrderTestBuilder,
        types::{Money, Price},
    };
    use rstest::rstest;
    use serde_json::Value;

    use super::*;
    use crate::{
        execution::account::ReservationId,
        http::{
            models::{BookSide, Event, Field, Fill, FixedPoint, Market, OutcomeSide},
            parse::parse_instrument,
        },
        websocket::messages::KalshiDataMessage,
    };

    fn instrument() -> BinaryOption {
        let f: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let market: Market =
            serde_json::from_value(f["definitions"]["live"]["market"].clone()).unwrap();
        let event: Event =
            serde_json::from_value(f["definitions"]["live"]["event"].clone()).unwrap();
        parse_instrument(&market, &event, UnixNanos::from(1)).unwrap()
    }

    fn source(instrument: &BinaryOption, side: OrderSide) -> VenueOrder {
        let f: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut source: VenueOrder = serde_json::from_value(f["order"]["order"].clone()).unwrap();
        source.ticker = instrument.id.symbol.to_string();

        source.book_side = if side == OrderSide::Buy {
            BookSide::Bid
        } else {
            BookSide::Ask
        };

        source.outcome_side = if side == OrderSide::Buy {
            OutcomeSide::Yes
        } else {
            OutcomeSide::No
        };

        source.yes_price_dollars = FixedPoint(Decimal::new(6001, 4));
        source.no_price_dollars = FixedPoint(Decimal::new(3999, 4));
        source.fill_count_fp = FixedPoint(Decimal::new(75, 2));
        source.remaining_count_fp = FixedPoint(Decimal::new(125, 2));
        source.initial_count_fp = FixedPoint(Decimal::from(2));
        source.expiration_time = Field::Null;
        source
    }

    fn neutral_recovery_row(instrument: &BinaryOption) -> VenueOrder {
        let mut row = source(instrument, OrderSide::Buy);
        row.initial_count_fp = FixedPoint(Decimal::new(125, 2));
        row.yes_price_dollars = FixedPoint(Decimal::new(60, 2));
        row.no_price_dollars = FixedPoint(Decimal::new(40, 2));
        row.self_trade_prevention_type = Field::Value(SelfTradePrevention::TakerAtCross);
        row.status = VenueStatus::Canceled;
        row.fill_count_fp = FixedPoint(Decimal::ZERO);
        row.remaining_count_fp = FixedPoint(Decimal::ZERO);

        for amount in [
            &mut row.maker_fill_cost_dollars,
            &mut row.taker_fill_cost_dollars,
            &mut row.maker_fees_dollars,
            &mut row.taker_fees_dollars,
        ] {
            *amount = FixedPoint(Decimal::ZERO);
        }

        row
    }

    fn report(source: &VenueOrder, instrument: &BinaryOption, account_id: AccountId) -> FillReport {
        let f: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut fill: Fill = serde_json::from_value(f["fills"]["fills"][0].clone()).unwrap();
        fill.order_id = source.order_id.clone();
        fill.ticker = source.ticker.clone();
        fill.market_ticker = source.ticker.clone();
        fill.book_side = source.book_side;
        fill.outcome_side = source.outcome_side;
        fill.yes_price_dollars = source.yes_price_dollars;
        fill.no_price_dollars = source.no_price_dollars;
        fill.count_fp = source.fill_count_fp;
        reports::fill(&fill, instrument, account_id, source, UnixNanos::from(543)).unwrap()
    }

    fn submitted(instrument: &BinaryOption, side: OrderSide, client_id: &str) -> OrderAny {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from(client_id))
            .side(side)
            .quantity(Quantity::from("2.00"))
            .price(Price::from("0.600000"))
            .time_in_force(TimeInForce::Gtc)
            .build();

        let submitted = OrderSubmitted::new(
            order.trader_id(),
            order.strategy_id(),
            instrument.id,
            order.client_order_id(),
            AccountId::from("KALSHI-007"),
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(2),
            None,
        );

        order.apply(OrderEventAny::Submitted(submitted)).unwrap();
        order
    }

    fn state(order: OrderAny, instrument: &BinaryOption) -> PrivateState {
        let mut state = PrivateState::new();
        state.restore(order);
        state.positions.insert(instrument.id, Decimal::ZERO);
        state
            .ledger
            .refresh(Decimal::new(1_000_001, 4), HashMap::new())
            .unwrap();
        state
    }

    fn emitter() -> (
        ExecutionEventEmitter,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
    ) {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();

        let mut emitter = ExecutionEventEmitter::new(
            get_atomic_clock_realtime(),
            "TRADER-001".into(),
            AccountId::from("KALSHI-007"),
            AccountType::Cash,
            Some(Currency::USD()),
        );

        emitter.set_sender(sender);
        (emitter, receiver)
    }

    pub(in crate::execution) fn cross_submission(
        id: &str,
        gtd: bool,
        maker: bool,
        post_only: bool,
    ) -> (
        submit::Submission,
        tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        tokio::sync::mpsc::UnboundedReceiver<super::super::stream::PrivateStreamCommand>,
    ) {
        let (mut submission, output, refresh) = submit::tests::pending_with_id(id);
        let fixture: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut market: Market =
            serde_json::from_value(fixture["definitions"]["live"]["market"].clone()).unwrap();
        let mut event: Event =
            serde_json::from_value(fixture["definitions"]["live"]["event"].clone()).unwrap();
        market.exchange_index = Field::Value(3);
        event.exchange_index = Field::Value(3);
        submission.definition = parse_instrument(&market, &event, UnixNanos::from(1)).unwrap();
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        builder
            .instrument_id(submission.definition.id)
            .client_order_id(id.into())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.25"))
            .price(Price::from("0.60"))
            .time_in_force(TimeInForce::Gtc)
            .post_only(post_only);

        if gtd {
            let expiry = get_atomic_clock_realtime().get_time_ns().as_seconds() + 3600;
            builder
                .time_in_force(TimeInForce::Gtd)
                .expire_time(UnixNanos::from(expiry * 1_000_000_000));
        }

        submission.order = builder.build();
        submission.request = submit::request(&submission.order, None, 3, 0).unwrap();

        if maker {
            submission.request.self_trade_prevention_type = SelfTradePrevention::Maker;
        }

        submission
            .state
            .lock()
            .unwrap()
            .ledger
            .refresh(Decimal::new(100_001, 4), HashMap::new())
            .unwrap();
        (submission, output, refresh)
    }

    pub(in crate::execution) fn cross_wire(order: &OrderAny, venue: &str) -> Value {
        serde_json::json!({
            "type": "user_order",
            "sid": 1,
            "msg": {
                "order_id": venue,
                "client_order_id": order.client_order_id().as_str(),
                "ticker": order.instrument_id().symbol.as_str(),
                "exchange_index": 3,
                "book_side": "bid",
                "outcome_side": "yes",
                "status": "canceled",
                "fill_count_fp": "0.00",
                "remaining_count_fp": "0.00",
                "initial_count_fp": "1.25",
                "yes_price_dollars": "0.60",
                "maker_fill_cost_dollars": "0.0000",
                "taker_fill_cost_dollars": "0.0000",
                "maker_fees_dollars": "0.0000",
                "taker_fees_dollars": "0.0000",
                "last_update_reason": "PostOnlyCrossCancel",
            }
        })
    }

    pub(in crate::execution) fn empty_cross_snapshot() -> KalshiExecutionSnapshot {
        let fixtures: Value =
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

    fn admit_cross(submission: &mut submit::Submission) {
        let mut state = submission.state.lock().unwrap();
        state
            .submit(
                &mut submission.order,
                Decimal::new(75, 2),
                None,
                &submission.emitter,
                Some(submission.command_id),
            )
            .unwrap();
        state.record_single_create(&submission.order, &submission.request);
    }

    fn cross_notice(state: &mut PrivateState, wire: Value) {
        let message: KalshiWsMessage = serde_json::from_value(wire).unwrap();

        let _ = state.notice(
            &message,
            true,
            Some(&AccountQuery {
                subaccount: 0,
                exchange_index: 3,
            }),
        );
    }

    fn cross_oracle(
        submission: &submit::Submission,
        output: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        sources: &RecoverySources,
        snapshot: &KalshiExecutionSnapshot,
        qualifies: bool,
        bound: bool,
    ) {
        let client = submission.order.client_order_id();
        let venue = VenueOrderId::from("cross-recovery");
        let account = submission.emitter.account_id();
        let hold = Decimal::new(75, 2);
        let total = Decimal::new(100_001, 4);
        let mut state = submission.state.lock().unwrap();
        let cutoff = state.begin_recovery_reads();
        assert_eq!(state.ledger.client_reservation(client), Some(hold));
        assert_eq!(
            state.ledger.balance().unwrap().free.as_decimal(),
            total - hold
        );
        let candidates = state.cross_candidates(cutoff, account, sources, snapshot, &[]);

        if !qualifies {
            assert!(candidates.is_empty());
            assert_eq!(state.ledger.client_reservation(client), Some(hold));
            assert_eq!(
                state.orders[&client].order.status(),
                if bound {
                    OrderStatus::Accepted
                } else {
                    OrderStatus::Submitted
                }
            );
            assert!(output.try_recv().is_err());
            return;
        }

        assert_eq!(candidates, [CrossCandidate { client, venue }]);
        let mut no_client_hold =
            HashMap::from([(ReservationId::Client("different-client".into()), hold)]);
        state.ledger.refresh(total, no_client_hold.clone()).unwrap();
        assert_eq!(state.ledger.balance().unwrap().locked.as_decimal(), hold);
        assert!(
            state
                .cross_candidates(cutoff, account, sources, snapshot, &[])
                .is_empty()
        );
        no_client_hold.clear();
        state
            .ledger
            .refresh(
                total,
                HashMap::from([(ReservationId::Client(client), hold)]),
            )
            .unwrap();
        assert_eq!(state.ledger.client_reservation(client), Some(hold));
        assert!(
            state
                .check_recovery_notices_with_crosses(
                    snapshot,
                    &[],
                    &RecoveryNotices::default(),
                    u64::MAX,
                    &candidates,
                )
                .is_ok()
        );
        let staged = state
            .stage_rejection(
                client,
                submit::POST_ONLY_CROSS_REASON,
                true,
                &submission.emitter,
                Some(submission.command_id),
            )
            .unwrap();
        state
            .route_rejection(client, staged, &submission.emitter)
            .unwrap();
        state.record_cross_rejection(CrossCandidate { client, venue });
        assert_eq!(state.ledger.client_reservation(client), None);
        assert_eq!(state.ledger.balance().unwrap().free.as_decimal(), total);
        let order = &state.orders[&client].order;
        assert_eq!(order.status(), OrderStatus::Rejected);
        assert_eq!(order.venue_order_id(), None);
        assert!(order.trade_ids().is_empty());
        assert!(
            matches!(output.try_recv().unwrap(), ExecutionEvent::Order(OrderEventAny::Rejected(event))
            if event.client_order_id == client && event.due_post_only && !event.reconciliation
                && event.reason == submit::POST_ONLY_CROSS_REASON)
        );
        assert!(output.try_recv().is_err());
    }

    #[rstest]
    #[case::optional_omitted("optional")]
    #[case::no_venue("no_venue")]
    #[case::no_client("no_client")]
    #[case::unknown_client("unknown_client")]
    #[case::wrong_reason("wrong_reason")]
    #[case::wrong_ticker("wrong_ticker")]
    #[case::opposite_direction("opposite")]
    #[case::inconsistent_direction("direction")]
    #[case::wrong_yes("wrong_yes")]
    #[case::bad_complement("bad_complement")]
    #[case::no_initial("no_initial")]
    #[case::wrong_initial("wrong_initial")]
    #[case::not_canceled("not_canceled")]
    #[case::no_filled("no_filled")]
    #[case::positive_filled("positive_filled")]
    #[case::no_remaining("no_remaining")]
    #[case::positive_remaining("positive_remaining")]
    #[case::false_post_only("false_post_only")]
    #[case::wrong_gtd_expiry("wrong_expiry")]
    #[case::omitted_gtd_expiry("omitted_expiry")]
    #[case::no_yes("no_yes")]
    #[case::no_maker_cost("no_maker_fill_cost_dollars")]
    #[case::positive_maker_cost("positive_maker_fill_cost_dollars")]
    #[case::no_taker_cost("no_taker_fill_cost_dollars")]
    #[case::positive_taker_cost("positive_taker_fill_cost_dollars")]
    #[case::no_maker_fee("no_maker_fees_dollars")]
    #[case::positive_maker_fee("positive_maker_fees_dollars")]
    #[case::no_taker_fee("no_taker_fees_dollars")]
    #[case::positive_taker_fee("positive_taker_fees_dollars")]
    #[case::conflicting_stp("stp")]
    #[case::conflicting_cancel_on_pause("pause")]
    fn post_only_cross_terms(#[case] case: &str) {
        let variants = if case == "wrong_expiry" {
            4
        } else if case == "omitted_expiry" {
            2
        } else {
            1
        };

        for variant in 0..variants {
            let (mut submission, mut output, _refresh) = cross_submission(
                "cross-terms",
                matches!(case, "wrong_expiry" | "omitted_expiry") && variant != 3,
                case == "stp",
                true,
            );
            admit_cross(&mut submission);
            assert!(matches!(
                output.try_recv().unwrap(),
                ExecutionEvent::Account(_)
            ));
            assert!(matches!(
                output.try_recv().unwrap(),
                ExecutionEvent::Order(OrderEventAny::Submitted(_))
            ));
            assert!(!submission.resolve_outcome(
                Err(crate::http::error::KalshiHttpError::Status(503)),
                Some(submit::SingleCreateBody(None)),
            ));

            let mut wire = cross_wire(&submission.order, "cross-recovery");
            let msg = wire["msg"].as_object_mut().unwrap();

            let change = match case {
                "no_venue" => Some(("order_id", Value::Null)),
                "no_client" => Some(("client_order_id", Value::Null)),
                "unknown_client" => Some(("client_order_id", "other-client".into())),
                "wrong_reason" => Some(("last_update_reason", "ExpiryCancel".into())),
                "wrong_ticker" => Some(("ticker", "OTHER".into())),
                "opposite" => {
                    msg.insert("book_side".into(), "ask".into());
                    Some(("outcome_side", "no".into()))
                }
                "direction" => Some(("outcome_side", "no".into())),
                "wrong_yes" => {
                    msg.insert("no_price_dollars".into(), "0.50".into());
                    Some(("yes_price_dollars", "0.50".into()))
                }
                "bad_complement" => Some(("no_price_dollars", "0.50".into())),
                "no_initial" => Some(("initial_count_fp", Value::Null)),
                "wrong_initial" => Some(("initial_count_fp", "1.00".into())),
                "not_canceled" => Some(("status", "resting".into())),
                "no_filled" => Some(("fill_count_fp", Value::Null)),
                "positive_filled" => Some(("fill_count_fp", "0.25".into())),
                "no_remaining" => Some(("remaining_count_fp", Value::Null)),
                "positive_remaining" => Some(("remaining_count_fp", "0.25".into())),
                "false_post_only" => Some(("post_only", false.into())),
                "no_yes" => Some(("yes_price_dollars", Value::Null)),
                "stp" => Some(("self_trade_prevention_type", "taker_at_cross".into())),
                "pause" => Some(("cancel_order_on_pause", true.into())),
                "wrong_expiry" if variant == 3 => Some((
                    "expiration_ts_ms",
                    jiff::Timestamp::now().as_millisecond().into(),
                )),
                "wrong_expiry" | "omitted_expiry" if case == "wrong_expiry" || variant == 1 => {
                    let ms = submission.request.expiration_time.unwrap() * 1000;

                    if variant != 0 || case == "omitted_expiry" {
                        let iso = jiff::Timestamp::from_millisecond(
                            ms + i64::from(case == "wrong_expiry"),
                        )
                        .unwrap();
                        msg.insert("expiration_time".into(), iso.to_string().into());
                    }

                    if case == "omitted_expiry" {
                        msg.insert("self_trade_prevention_type".into(), "taker_at_cross".into());
                    }

                    (variant != 2).then_some((
                        "expiration_ts_ms",
                        (ms + i64::from(case == "wrong_expiry" && variant == 0)).into(),
                    ))
                }
                _ => EXECUTION_AMOUNTS.into_iter().find_map(|key| {
                    if case.strip_prefix("no_") == Some(key) {
                        Some((key, Value::Null))
                    } else if case.strip_prefix("positive_") == Some(key) {
                        Some((key, "0.0001".into()))
                    } else {
                        None
                    }
                }),
            };

            if let Some((key, value)) = change {
                if value.is_null() {
                    msg.remove(key);
                } else {
                    msg.insert(key.into(), value);
                }
            }

            cross_notice(&mut submission.state.lock().unwrap(), wire);
            cross_oracle(
                &submission,
                &mut output,
                &RecoverySources::default(),
                &empty_cross_snapshot(),
                matches!(case, "optional" | "omitted_expiry"),
                false,
            );
        }
    }

    #[rstest]
    #[case::gtc_null_time(false, Some(Value::Null), None, true)]
    #[case::gtc_null_millis(false, None, Some(Value::Null), true)]
    #[case::gtc_both_null(false, Some(Value::Null), Some(Value::Null), true)]
    #[case::gtc_null_and_zero(false, Some(Value::Null), Some(0.into()), false)]
    #[case::gtc_string_null(false, Some("null".into()), Some(Value::Null), false)]
    #[case::gtd_null_time(true, Some(Value::Null), None, false)]
    #[case::gtd_null_millis(true, None, Some(Value::Null), false)]
    #[case::gtd_both_null(true, Some(Value::Null), Some(Value::Null), false)]
    #[case::gtd_exact_time_null_millis(true, Some("exact".into()), Some(Value::Null), false)]
    #[case::gtd_exact_millis_null_time(true, Some(Value::Null), Some("exact".into()), false)]
    #[case::gtd_both_exact(true, Some("exact".into()), Some("exact".into()), true)]
    fn post_only_cross_literal_expiration(
        #[case] gtd: bool,
        #[case] time: Option<Value>,
        #[case] millis: Option<Value>,
        #[case] qualifies: bool,
    ) {
        let (mut submission, mut output, _refresh) = cross_submission("expiry", gtd, false, true);
        admit_cross(&mut submission);

        while output.try_recv().is_ok() {}
        assert!(!submission.resolve_outcome(
            Err(crate::http::error::KalshiHttpError::Status(503)),
            Some(submit::SingleCreateBody(None)),
        ));

        let omitted = cross_wire(&submission.order, "cross-recovery");
        let mut wire = omitted.clone();
        if let Some(value) = time {
            wire["msg"]["expiration_time"] = if value == "exact" {
                jiff::Timestamp::from_second(submission.request.expiration_time.unwrap())
                    .unwrap()
                    .to_string()
                    .into()
            } else {
                value
            };
        }

        if let Some(value) = millis {
            wire["msg"]["expiration_ts_ms"] = if value == "exact" {
                (submission.request.expiration_time.unwrap() * 1_000).into()
            } else {
                value
            };
        }

        {
            let mut state = submission.state.lock().unwrap();
            cross_notice(&mut state, wire);

            if !qualifies {
                cross_notice(&mut state, omitted);
            }
        }

        cross_oracle(
            &submission,
            &mut output,
            &RecoverySources::default(),
            &empty_cross_snapshot(),
            qualifies,
            false,
        );
    }

    #[rstest]
    #[case::decode(false, false, "{", None, false)]
    #[case::response(true, false, "{}", None, false)]
    #[case::wrapped_decode(false, true, "{}", Some(b"{".as_slice()), false)]
    #[case::wrapped_response(true, true, "{", None, false)]
    #[case::original_utf8(true, false, "{}", Some(b"{\"detail\":\"\xff\"}".as_slice()), false)]
    fn post_only_cross_retained_success_errors(
        #[case] response: bool,
        #[case] wrapped: bool,
        #[case] retained: &str,
        #[case] original: Option<&[u8]>,
        #[case] qualifies: bool,
    ) {
        use crate::http::error::{KalshiHttpError, ResponseEvidence};

        let (mut submission, mut output, _refresh) =
            cross_submission("retained", false, false, true);
        let (mut other, mut other_output, _refresh) =
            cross_submission("retained-other", false, false, true);
        other.state = Arc::clone(&submission.state);
        admit_cross(&mut submission);
        admit_cross(&mut other);

        while output.try_recv().is_ok() {}

        while other_output.try_recv().is_ok() {}

        let evidence = Box::new(ResponseEvidence {
            body: retained.to_owned().into(),
            venue: None,
            retry_after: None,
            request_id: None,
        });

        let retained_error = if response {
            KalshiHttpError::Response {
                status: 201,
                reason: "invalid acknowledgment",
                evidence,
            }
        } else {
            KalshiHttpError::Decode {
                status: 201,
                line: 1,
                column: 1,
                evidence,
            }
        };

        let retained_error = if wrapped {
            KalshiHttpError::AfterSend(Box::new(retained_error))
        } else {
            retained_error
        };

        assert!(!submission.resolve_outcome(
            Err(retained_error),
            Some(submit::SingleCreateBody(original))
        ));

        let mut state = submission.state.lock().unwrap();
        state.restore(submission.order.clone());
        state.resolve_single_create(&submission.order, false);
        state.resolve_single_create(&other.order, false);
        cross_notice(&mut state, cross_wire(&submission.order, "cross-recovery"));
        cross_notice(&mut state, cross_wire(&other.order, "cross-other"));
        let candidates = state.cross_candidates(
            u64::MAX,
            submission.emitter.account_id(),
            &RecoverySources::default(),
            &empty_cross_snapshot(),
            &[],
        );
        assert_eq!(candidates.len(), 1 + usize::from(qualifies));
        assert_eq!(
            candidates
                .iter()
                .any(|candidate| candidate.client == submission.order.client_order_id()),
            qualifies
        );
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.client == other.order.client_order_id())
        );
        assert_eq!(
            state.ledger.balance().unwrap().locked.as_decimal(),
            Decimal::new(150, 2)
        );
        assert!(output.try_recv().is_err());
    }

    #[rstest]
    fn recovery_shares_venue_evidence_until_last_create_resolves() {
        let (mut first, _output, _refresh) = cross_submission("first", false, false, true);
        let (mut second, _output, _refresh) = cross_submission("second", false, false, true);
        second.state = Arc::clone(&first.state);
        admit_cross(&mut first);
        admit_cross(&mut second);
        let mut state = first.state.lock().unwrap();
        let mut sources = RecoverySources::default();
        let mut row = neutral_recovery_row(&first.definition);
        for i in 0..1_000 {
            row.client_order_id = format!("indexed-client-{i}");
            row.order_id = format!("indexed-venue-{i}");

            for _ in 0..2 {
                state.observe_recovery_source(&mut sources, RecoverySource::Order(&row));
            }

            assert!(existing_client_id(&row.client_order_id).is_none());
        }

        assert_eq!(sources.len(), 1_000);
        assert_eq!(state.single_creates.venues.len(), 1_000);
        assert_eq!(state.single_creates.pending.len(), 2);
        cross_notice(&mut state, cross_wire(&first.order, "indexed-venue-500"));
        assert!(
            !state
                .single_creates
                .pending
                .contains_key(&first.order.client_order_id())
        );
        assert_eq!(state.single_creates.venues.len(), 1_000);
        state.bind_order("indexed-venue-999".into(), "bound-client".into());
        state.observe_recovery_source(&mut sources, RecoverySource::Order(&row));
        assert_eq!(state.single_creates.venues.len(), 999);
        state.resolve_single_create(&second.order, true);
        assert!(state.single_creates.venues.is_empty());
    }

    #[rstest]
    #[case::different_venue("venue")]
    #[case::shared_venue("collision")]
    #[case::same_identity("same")]
    #[case::external("external")]
    #[case::unknown("unknown")]
    #[case::remaining("remaining")]
    #[case::price("price")]
    #[case::quantity("quantity")]
    #[case::prevention("prevention")]
    #[case::cancel_on_pause("pause")]
    #[case::matching_cancel_on_pause("same_pause")]
    fn recovery_identity_survives_failed_pass(#[case] case: &str) {
        let (mut submission, mut output, _refresh) =
            cross_submission("failed-pass", false, false, true);
        submission.request.cancel_order_on_pause = Some(matches!(case, "pause" | "same_pause"));
        admit_cross(&mut submission);

        while output.try_recv().is_ok() {}

        {
            let mut state = submission.state.lock().unwrap();
            state.resolve_single_create(&submission.order, false);
            let mut row = neutral_recovery_row(&submission.definition);
            row.client_order_id = submission.order.client_order_id().to_string();
            row.order_id = "cross-recovery".to_owned();

            match case {
                "venue" | "collision" => row.order_id = "previous".to_owned(),
                "external" => row.client_order_id.clear(),
                "unknown" => row.status = VenueStatus::Unknown,
                "remaining" => row.remaining_count_fp = FixedPoint(Decimal::ONE),
                "price" => {
                    row.yes_price_dollars = FixedPoint(Decimal::new(61, 2));
                    row.no_price_dollars = FixedPoint(Decimal::new(39, 2));
                }
                "quantity" => row.initial_count_fp = FixedPoint(Decimal::from(2)),
                "prevention" => {
                    row.self_trade_prevention_type = Field::Value(SelfTradePrevention::Maker);
                }
                "pause" => row.cancel_order_on_pause = Field::Value(false),
                "same_pause" => row.cancel_order_on_pause = Field::Value(true),
                "same" => (),
                _ => unreachable!(),
            }

            let mut sources = RecoverySources::default();
            state.observe_recovery_source(&mut sources, RecoverySource::Order(&row));

            if case == "collision" {
                let mut notice = cross_wire(&submission.order, "previous");
                notice["msg"]["client_order_id"] = "another-client".into();
                cross_notice(&mut state, notice);
                state.clear_notices(u64::MAX, &[]);
                assert!(!state.has_single_creates());
            }
        }

        cross_notice(
            &mut submission.state.lock().unwrap(),
            cross_wire(&submission.order, "cross-recovery"),
        );
        cross_oracle(
            &submission,
            &mut output,
            &RecoverySources::default(),
            &empty_cross_snapshot(),
            matches!(case, "same" | "same_pause"),
            false,
        );
    }

    #[rstest]
    #[case::venue(false, false)]
    #[case::second_binding(false, true)]
    #[case::expiry(true, false)]
    fn post_only_cross_replay_identity(#[case] expiry: bool, #[case] second_binding: bool) {
        let (mut submission, mut output, _refresh) = cross_submission("replay", true, false, true);
        admit_cross(&mut submission);

        while output.try_recv().is_ok() {}
        let notice = cross_wire(&submission.order, "cross-recovery");

        {
            let mut state = submission.state.lock().unwrap();
            state.resolve_single_create(&submission.order, false);
            cross_notice(&mut state, notice.clone());
        }

        cross_oracle(
            &submission,
            &mut output,
            &RecoverySources::default(),
            &empty_cross_snapshot(),
            true,
            false,
        );
        let mut state = submission.state.lock().unwrap();
        cross_notice(&mut state, notice);
        state.check_order_notices([], u64::MAX).unwrap();
        state.clear_notices(u64::MAX, &[]);
        let mut replay = cross_wire(&submission.order, "cross-recovery");
        if expiry {
            replay["msg"]["expiration_ts_ms"] =
                (submission.order.expire_time().unwrap().as_millis() + 1).into();
        } else {
            if second_binding {
                state.bind_order(
                    VenueOrderId::from("other-venue"),
                    submission.order.client_order_id(),
                );
            }

            replay["msg"]["order_id"] = "other-venue".into();
        }

        cross_notice(&mut state, replay);
        assert!(state.check_order_notices([], u64::MAX).is_err());
    }

    #[rstest]
    #[case::rest_then_ws(true, false)]
    #[case::ws_then_rest(false, false)]
    #[case::rest_then_fill(true, true)]
    #[case::fill_then_rest(false, true)]
    fn recovery_identity_retains_affirmative_evidence(
        #[case] rest_first: bool,
        #[case] use_fill: bool,
    ) {
        let (mut affected, _output, _refresh) =
            cross_submission("index-affected", false, false, true);
        let (mut unrelated, _output, _refresh) =
            cross_submission("index-unrelated", false, false, true);
        unrelated.state = Arc::clone(&affected.state);
        admit_cross(&mut affected);
        admit_cross(&mut unrelated);
        let mut state = affected.state.lock().unwrap();
        for submission in [&affected, &unrelated] {
            state.resolve_single_create(&submission.order, false);
        }

        let mut sources = RecoverySources::default();
        let mut row = neutral_recovery_row(&affected.definition);
        row.client_order_id = affected.order.client_order_id().to_string();
        row.order_id = "index-rest-venue".to_owned();
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut fill: Fill = serde_json::from_value(fixtures["fills"]["fills"][0].clone()).unwrap();
        fill.order_id.clone_from(&row.order_id);
        let notice = cross_wire(&affected.order, "index-ws-venue");

        let observe = |state: &mut PrivateState, sources: &mut RecoverySources| {
            if use_fill {
                state.observe_recovery_source(sources, RecoverySource::Fill(&fill));
            } else {
                cross_notice(state, notice.clone());
            }
        };

        if !rest_first {
            observe(&mut state, &mut sources);
        }

        state.observe_recovery_source(&mut sources, RecoverySource::Order(&row));

        if rest_first {
            observe(&mut state, &mut sources);
        }

        state.clear_notices(u64::MAX, &[]);
        cross_notice(&mut state, cross_wire(&affected.order, &row.order_id));
        cross_notice(
            &mut state,
            cross_wire(&unrelated.order, "index-unrelated-venue"),
        );
        assert_eq!(
            state.cross_candidates(
                u64::MAX,
                affected.emitter.account_id(),
                &RecoverySources::default(),
                &empty_cross_snapshot(),
                &[],
            ),
            [CrossCandidate {
                client: unrelated.order.client_order_id(),
                venue: "index-unrelated-venue".into(),
            }]
        );
    }

    #[rstest]
    #[case::forward(false)]
    #[case::reverse(true)]
    fn recovery_venue_collision_disqualifies_both_clients(#[case] reverse: bool) {
        let (mut first, _first_output, _first_refresh) =
            cross_submission("index-first", false, false, true);
        let (mut second, _second_output, _second_refresh) =
            cross_submission("index-second", false, false, true);
        second.state = Arc::clone(&first.state);
        admit_cross(&mut first);
        admit_cross(&mut second);
        let mut state = first.state.lock().unwrap();
        let mut orders = [&first.order, &second.order];
        if reverse {
            orders.reverse();
        }

        let mut sources = RecoverySources::default();
        let mut row = neutral_recovery_row(&first.definition);
        row.order_id = "index-shared-venue".to_owned();

        for order in orders {
            state.resolve_single_create(order, false);
            row.client_order_id = order.client_order_id().to_string();
            state.observe_recovery_source(&mut sources, RecoverySource::Order(&row));
        }

        assert_eq!(sources.len(), 1);
        assert!(!state.has_single_creates());

        for order in orders {
            let client = order.client_order_id();
            cross_notice(&mut state, cross_wire(order, &row.order_id));
            assert_eq!(
                state.ledger.client_reservation(client),
                Some(Decimal::new(75, 2))
            );
        }

        assert!(
            state
                .cross_candidates(
                    u64::MAX,
                    first.emitter.account_id(),
                    &RecoverySources::default(),
                    &empty_cross_snapshot(),
                    &[],
                )
                .is_empty()
        );
    }

    #[rstest]
    #[case::clean("clean")]
    #[case::cold_restore("cold")]
    #[case::warm_restore("warm")]
    #[case::prior_acceptance("accepted")]
    #[case::contradictory_ack("ack")]
    #[case::prior_zero_report("zero_report")]
    #[case::prior_fill_report("fill_report")]
    #[case::venue_only_fill_report("venue_report")]
    #[case::venue_only_order_report("order_report")]
    #[case::unrelated_order_report("unrelated_report")]
    #[case::binding_conflict("binding")]
    #[case::rest_same_client("rest_client")]
    #[case::rest_same_venue("rest_venue")]
    #[case::ws_fill("ws_fill")]
    #[case::disputed_venue("disputed")]
    #[case::partial_then_valid("partial")]
    #[case::ordinary_then_cross("ordinary")]
    #[case::conflicting_client("client")]
    #[case::conflicting_price("price")]
    #[case::conflicting_price_without_venue("price_no_venue")]
    #[case::conflicting_price_invalid_venue("price_invalid_venue")]
    #[case::incomplete_then_complete("incomplete")]
    #[case::non_post_only("non_post")]
    #[case::ws_client_conflicting_venue("ws_client")]
    fn post_only_cross_evidence(#[case] case: &str) {
        use crate::http::error::KalshiHttpError;

        let (mut submission, mut output, _refresh) =
            cross_submission("cross-evidence", false, false, case != "non_post");
        let id = submission.order.client_order_id();
        let account = submission.emitter.account_id();
        let venue = VenueOrderId::from("cross-recovery");
        let now = get_atomic_clock_realtime().get_time_ns();
        let wire = cross_wire(&submission.order, venue.as_str());
        let mut sources = RecoverySources::default();
        let snapshot = empty_cross_snapshot();

        let mut cache = Cache::default();

        if matches!(case, "order_report" | "unrelated_report") {
            let other = submitted(&submission.definition, OrderSide::Buy, "prior-order");
            let mut row = source(&submission.definition, OrderSide::Buy);
            row.client_order_id = other.client_order_id().to_string();

            if case == "order_report" {
                row.order_id = venue.to_string();
            }

            let report = reports::order(&row, &submission.definition, account, Some(&other), now)
                .unwrap()
                .unwrap();
            cache.add_order(other, None, None, false).unwrap();
            submission
                .state
                .lock()
                .unwrap()
                .admit_checked_reports(&cache, &[report], &[], None)
                .unwrap();
        }

        if case == "venue_report" {
            let mut row = source(&submission.definition, OrderSide::Buy);
            row.order_id = venue.to_string();
            row.client_order_id.clear();
            let mut fill = report(&row, &submission.definition, account);
            fill.client_order_id = None;
            let mut state = submission.state.lock().unwrap();
            state
                .admit_checked_reports(&cache, &[], &[fill], None)
                .unwrap();
            assert!(state.reports_admitted);
        }

        admit_cross(&mut submission);
        assert!(matches!(
            output.try_recv().unwrap(),
            ExecutionEvent::Account(_)
        ));
        assert!(matches!(
            output.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Submitted(_))
        ));
        cache
            .add_order(submission.order.clone(), None, None, false)
            .unwrap();

        if matches!(case, "zero_report" | "fill_report") {
            let mut row = source(&submission.definition, OrderSide::Buy);
            row.order_id = venue.to_string();
            row.client_order_id = id.to_string();
            row.status = VenueStatus::Resting;
            row.remaining_count_fp = FixedPoint(Decimal::new(125, 2));
            let mut state = submission.state.lock().unwrap();

            if case == "zero_report" {
                row.fill_count_fp = FixedPoint(Decimal::ZERO);
                let report = reports::order(&row, &submission.definition, account, None, now)
                    .unwrap()
                    .unwrap();
                assert!(PrivateState::order_report_received(&cache, &report));
                state
                    .admit_checked_reports(&cache, &[report], &[], None)
                    .unwrap();
                assert!(!state.reports_admitted);
            } else {
                let fill = report(&row, &submission.definition, account);
                state
                    .admit_checked_reports(&cache, &[], &[fill], None)
                    .unwrap();
                assert!(state.reports_admitted);
            }
        }

        if case == "ack" {
            let fixtures: Value =
                serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
            let mut ack = fixtures["create"].clone();
            ack["client_order_id"] = "different-client".into();
            let bytes = serde_json::to_vec(&ack).unwrap();
            assert!(!submission.resolve_outcome(
                Ok(serde_json::from_value(ack).unwrap()),
                Some(submit::SingleCreateBody(Some(&bytes))),
            ));
        } else {
            assert!(!submission.resolve_outcome(
                Err(KalshiHttpError::Status(503)),
                Some(submit::SingleCreateBody(None))
            ));
        }

        match case {
            "cold" => {
                let mut cold = PrivateState::new();
                cold.restore(submission.order.clone());
                cold.ledger
                    .refresh(
                        Decimal::new(100_001, 4),
                        HashMap::from([(ReservationId::Client(id), Decimal::new(75, 2))]),
                    )
                    .unwrap();
                *submission.state.lock().unwrap() = cold;
            }
            "warm" => submission
                .state
                .lock()
                .unwrap()
                .restore(submission.order.clone()),
            "accepted" => {
                submission
                    .state
                    .lock()
                    .unwrap()
                    .acknowledge(
                        id,
                        "accepted-venue".into(),
                        now,
                        Decimal::ZERO,
                        &submission.emitter,
                        Some(submission.command_id),
                    )
                    .unwrap();
                assert!(matches!(
                    output.try_recv().unwrap(),
                    ExecutionEvent::Order(OrderEventAny::Accepted(_))
                ));
            }
            "binding" => {
                let mut other = submitted(&submission.definition, OrderSide::Buy, "other-order");
                other
                    .apply(OrderEventAny::Accepted(OrderAccepted::new(
                        other.trader_id(),
                        other.strategy_id(),
                        other.instrument_id(),
                        other.client_order_id(),
                        venue,
                        account,
                        UUID4::new(),
                        now,
                        now,
                        false,
                        None,
                    )))
                    .unwrap();
                submission.state.lock().unwrap().restore(other);
            }
            "rest_client" | "rest_venue" => {
                let mut row = neutral_recovery_row(&submission.definition);
                row.order_id = if case == "rest_venue" {
                    venue.as_str()
                } else {
                    "different-venue"
                }
                .to_owned();

                row.client_order_id = if case == "rest_client" {
                    id.as_str()
                } else {
                    "different-client"
                }
                .to_owned();

                submission
                    .state
                    .lock()
                    .unwrap()
                    .observe_recovery_source(&mut sources, RecoverySource::Order(&row));
            }
            "ws_fill" | "disputed" | "ws_client" => {
                let mut state = submission.state.lock().unwrap();
                let fixtures: Value =
                    serde_json::from_str(include_str!("../../test_data/rest_responses.json"))
                        .unwrap();
                let mut fill: Fill =
                    serde_json::from_value(fixtures["fills"]["fills"][0].clone()).unwrap();
                fill.ticker = submission.order.instrument_id().symbol.to_string();
                fill.market_ticker.clone_from(&fill.ticker);

                let ws_venue = if case == "ws_fill" {
                    venue.as_str()
                } else {
                    "different-venue"
                };

                if case == "ws_client" {
                    let mut other =
                        submitted(&submission.definition, OrderSide::Buy, "other-order");
                    let other_venue = VenueOrderId::from(ws_venue);
                    let trader = other.trader_id();
                    let strategy = other.strategy_id();
                    let instrument = other.instrument_id();
                    let client = other.client_order_id();
                    let quantity = other.quantity();

                    let other_fill = OrderFilled::new(
                        trader,
                        strategy,
                        instrument,
                        client,
                        other_venue,
                        account,
                        TradeId::new(&fill.fill_id),
                        OrderSide::Buy,
                        OrderType::Limit,
                        quantity,
                        Price::from("0.60"),
                        Currency::USD(),
                        LiquiditySide::Maker,
                        UUID4::new(),
                        now,
                        now,
                        false,
                        None,
                        Some(Money::from_decimal_exact(Decimal::ZERO, Currency::USD()).unwrap()),
                        None,
                        None,
                    );

                    other
                        .apply(OrderEventAny::Accepted(OrderAccepted::new(
                            trader,
                            strategy,
                            instrument,
                            client,
                            other_venue,
                            account,
                            UUID4::new(),
                            now,
                            now,
                            false,
                            None,
                        )))
                        .unwrap();
                    other.apply(OrderEventAny::Filled(other_fill)).unwrap();
                    cache.add_order(other.clone(), None, None, false).unwrap();
                    state.restore(other);
                    state
                        .ledger
                        .refresh(
                            Decimal::new(100_001, 4),
                            HashMap::from([(ReservationId::Client(id), Decimal::new(75, 2))]),
                        )
                        .unwrap();
                }

                let event = serde_json::json!({"type": "fill", "sid": 1, "msg": {
                    "trade_id": fill.fill_id, "order_id": ws_venue, "market_ticker": fill.ticker,
                    "client_order_id": if case == "ws_client" { id.as_str() } else { "unrelated-client" },
                }});
                cross_notice(&mut state, event);

                if case == "ws_client" {
                    state
                        .check_recovery_notices(
                            &snapshot,
                            &[],
                            &RecoveryNotices::default(),
                            u64::MAX,
                        )
                        .unwrap();
                }

                if case == "disputed" {
                    fill.order_id = venue.to_string();
                    assert_eq!(
                        state.observe_recovery_fill(&fill),
                        Some("different-venue".into())
                    );
                    assert!(state.has_disputed_fill(submission.order.instrument_id(), venue));
                }
            }
            "partial"
            | "ordinary"
            | "client"
            | "price"
            | "price_no_venue"
            | "price_invalid_venue"
            | "incomplete" => {
                let mut prior = wire.clone();

                match case {
                    "partial" => {
                        prior["msg"].as_object_mut().unwrap().remove("book_side");
                    }
                    "ordinary" => prior["msg"]["last_update_reason"] = "ExpiryCancel".into(),
                    "client" => prior["msg"]["client_order_id"] = "different-client".into(),
                    "price" | "price_no_venue" | "price_invalid_venue" => {
                        prior["msg"]["yes_price_dollars"] = "0.50".into();
                        if case == "price_no_venue" {
                            prior["msg"].as_object_mut().unwrap().remove("order_id");
                        } else if case == "price_invalid_venue" {
                            prior["msg"]["order_id"] = "".into();
                        }
                    }
                    "incomplete" => {
                        prior["msg"]
                            .as_object_mut()
                            .unwrap()
                            .remove("maker_fees_dollars");
                    }
                    _ => unreachable!(),
                }

                cross_notice(&mut submission.state.lock().unwrap(), prior);
            }
            _ => (),
        }

        cross_notice(&mut submission.state.lock().unwrap(), wire);
        cross_oracle(
            &submission,
            &mut output,
            &sources,
            &snapshot,
            matches!(case, "clean" | "warm" | "unrelated_report"),
            case == "accepted",
        );
    }

    #[rstest]
    #[case::unrelated("other", "cross-recovery", true)]
    #[case::client_overlap("target", "cross-recovery", false)]
    #[case::venue_overlap("other", "returned-venue", false)]
    #[case::both_overlap("target", "returned-venue", false)]
    fn post_only_cross_evidence_from_another_acknowledgment(
        #[case] returned_client: &str,
        #[case] notice_venue: &str,
        #[case] qualifies: bool,
        #[values(false, true)] notice_first: bool,
    ) {
        use crate::http::error::KalshiHttpError;

        let (mut target, mut events, _refresh) = cross_submission("target", false, false, true);
        let (mut requester, mut requester_events, _refresh) =
            cross_submission("requester", false, false, true);
        requester.state = Arc::clone(&target.state);
        admit_cross(&mut target);
        admit_cross(&mut requester);
        let wire = cross_wire(&target.order, notice_venue);
        if notice_first {
            cross_notice(&mut target.state.lock().unwrap(), wire.clone());
        }

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut response = fixtures["create"].clone();
        response["client_order_id"] = returned_client.into();
        response["order_id"] = "returned-venue".into();
        let bytes = serde_json::to_vec(&response).unwrap();
        assert!(!requester.resolve_outcome(
            Ok(serde_json::from_value(response).unwrap()),
            Some(submit::SingleCreateBody(Some(&bytes))),
        ));
        // A late ambiguity result must preserve earlier affirmative evidence.
        assert!(!target.resolve_outcome(
            Err(KalshiHttpError::Status(503)),
            Some(submit::SingleCreateBody(None))
        ));

        if !notice_first {
            cross_notice(&mut target.state.lock().unwrap(), wire);
        }

        let target_id = target.order.client_order_id();
        let requester_id = requester.order.client_order_id();
        let mut state = target.state.lock().unwrap();
        let cutoff = state.begin_recovery_reads();
        let proposals = state.cross_candidates(
            cutoff,
            target.emitter.account_id(),
            &RecoverySources::default(),
            &empty_cross_snapshot(),
            &[],
        );

        for proposal in proposals {
            let rejection = state
                .stage_rejection(
                    proposal.client,
                    submit::POST_ONLY_CROSS_REASON,
                    true,
                    &target.emitter,
                    Some(target.command_id),
                )
                .unwrap();
            state
                .route_rejection(proposal.client, rejection, &target.emitter)
                .unwrap();
        }

        let orders = || [target_id, requester_id].map(|id| state.orders[&id].order.status());
        let hold = Decimal::new(75, 2);
        assert_eq!(
            (
                orders(),
                state.ledger.balance().unwrap().locked.as_decimal()
            ),
            if qualifies {
                ([OrderStatus::Rejected, OrderStatus::Submitted], hold)
            } else {
                ([OrderStatus::Submitted; 2], hold + hold)
            }
        );
        assert_eq!(state.ledger.client_reservation(requester_id), Some(hold));
        assert_eq!(
            state.ledger.client_reservation(target_id),
            (!qualifies).then_some(hold)
        );

        for output in [&mut events, &mut requester_events] {
            assert!(matches!(
                output.try_recv().unwrap(),
                ExecutionEvent::Account(_)
            ));
            assert!(matches!(
                output.try_recv().unwrap(),
                ExecutionEvent::Order(OrderEventAny::Submitted(_))
            ));
        }

        if qualifies {
            assert!(matches!(events.try_recv().unwrap(),
                ExecutionEvent::Order(OrderEventAny::Rejected(event))
                if event.client_order_id == target_id && event.due_post_only && !event.reconciliation));
        }

        assert!(events.try_recv().is_err());
        assert!(requester_events.try_recv().is_err());
    }

    #[rstest]
    fn post_only_cross_coverage_preserves_ordinary_notice() {
        use crate::http::error::{KalshiHttpError, ResponseEvidence};

        let (mut submission, mut output, mut refresh) = submit::tests::pending();
        let instrument = &submission.definition;
        let id = submission.order.client_order_id();
        submission.order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .client_order_id(id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.25"))
            .price(Price::from("0.600000"))
            .time_in_force(TimeInForce::Gtc)
            .post_only(true)
            .build();
        submission.request = submit::request(&submission.order, None, 3, 0).unwrap();

        let baseline = {
            let mut state = submission.state.lock().unwrap();
            state.ledger.refresh(Decimal::ONE, HashMap::new()).unwrap();
            let baseline = state.ledger.balance().unwrap();
            state
                .submit(
                    &mut submission.order,
                    Decimal::new(75, 2),
                    None,
                    &submission.emitter,
                    Some(submission.command_id),
                )
                .unwrap();
            assert_eq!(
                state.ledger.balance().unwrap().locked.as_decimal(),
                Decimal::new(75, 2)
            );
            baseline
        };
        assert!(matches!(
            output.try_recv().unwrap(),
            ExecutionEvent::Account(_)
        ));
        assert!(matches!(
            output.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Submitted(_))
        ));

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let body = &fixtures["reject_post_only"];
        let e = KalshiHttpError::Venue {
            status: 400,
            evidence: Box::new(ResponseEvidence {
                body: body.to_string().into(),
                venue: Some(serde_json::from_value(body.clone()).unwrap()),
                retry_after: None,
                request_id: None,
            }),
        };
        assert!(submission.resolve(Err(e)));
        assert!(matches!(
            output.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Rejected(event))
                if event.client_order_id == id && event.due_post_only
                    && event.reason == "Post-only order would cross"
        ));
        assert!(
            matches!(output.try_recv().unwrap(), ExecutionEvent::Account(event) if event.balances[0] == baseline)
        );
        assert!(matches!(
            refresh.try_recv().unwrap(),
            super::super::stream::PrivateStreamCommand::Refresh
        ));
        assert!(refresh.try_recv().is_err());

        let mut row = fixtures["order"]["order"].clone();
        row["order_id"] = "cross-order".into();
        row["client_order_id"] = id.as_str().into();
        row["ticker"] = instrument.id.symbol.as_str().into();
        row["book_side"] = "bid".into();
        row["outcome_side"] = "yes".into();
        row["status"] = "canceled".into();
        row["yes_price_dollars"] = "0.6000".into();
        row["no_price_dollars"] = "0.4000".into();
        row["initial_count_fp"] = "1.25".into();
        for key in [
            "fill_count_fp",
            "remaining_count_fp",
            "maker_fees_dollars",
            "taker_fees_dollars",
            "maker_fill_cost_dollars",
            "taker_fill_cost_dollars",
        ] {
            row[key] = "0.00".into();
        }

        let source: VenueOrder = serde_json::from_value(row.clone()).unwrap();
        row["last_updated_ts_ms"] =
            (timestamp(&source.last_update_time).unwrap().as_u64() / 1_000_000).into();
        let mut notice = KalshiDataMessage {
            id: None,
            sid: 1,
            seq: None,
            sending_ts_ms: None,
            msg: row,
        };
        notice.msg["last_update_reason"] = "PostOnlyCrossCancel".into();
        let cross = KalshiWsMessage::UserOrder(notice.clone());
        let mut state = submission.state.lock().unwrap();
        state.notice(&cross, true, None).unwrap();
        state.notice(&cross, true, None).unwrap();
        state.check_order_notices([], u64::MAX).unwrap();
        state.clear_notices(u64::MAX, &[]);

        notice
            .msg
            .as_object_mut()
            .unwrap()
            .remove("last_update_reason");
        state
            .notice(&KalshiWsMessage::UserOrder(notice), true, None)
            .unwrap();
        state.notice(&cross, true, None).unwrap();
        assert_eq!(
            state
                .check_order_notices([], u64::MAX)
                .unwrap_err()
                .to_string(),
            "REST recovery lacks a notified order",
        );
        state.check_order_notices([&source], u64::MAX).unwrap();
        state.clear_notices(u64::MAX, &[]);
        state.check_order_notices([], u64::MAX).unwrap();
        assert_eq!(state.ledger.balance().unwrap(), baseline);
        assert!(output.try_recv().is_err());
    }

    #[rstest]
    #[case::new(false)]
    #[case::restored(true)]
    fn unsent_denial_rejects_conflicting_venue_identity(#[case] restored: bool) {
        let instrument = instrument();
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .client_order_id("client-a".into())
            .quantity(Quantity::from("1.25"))
            .price(Price::from("0.600000"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let mut state = PrivateState::new();
        if restored {
            state.restore(order.clone());
        }

        state
            .ledger
            .refresh(
                Decimal::ONE,
                HashMap::from([(ReservationId::Venue("external".into()), Decimal::new(25, 2))]),
            )
            .unwrap();
        let balance = state.ledger.balance().unwrap();
        let (emitter, mut output) = emitter();
        state
            .deny_submission(&mut order, "local validation", &emitter, None)
            .unwrap();
        assert_eq!(order.status(), OrderStatus::Denied);
        assert_eq!(
            state
                .source_order(&source(&instrument, OrderSide::Buy))
                .unwrap_err()
                .to_string(),
            "venue evidence conflicts with an unsent Kalshi order"
        );
        assert_eq!(state.ledger.balance().unwrap(), balance);
        assert!(matches!(
            output.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Denied(_))
        ));
        assert!(output.try_recv().is_err());
    }

    #[rstest]
    fn venue_rejection_does_not_conflict_with_recovered_order() {
        let instrument = instrument();
        let order = submitted(&instrument, OrderSide::Buy, "client-a");
        let id = order.client_order_id();
        let mut state = state(order, &instrument);
        let (emitter, mut output) = emitter();
        state
            .reject_submission(id, "Post-only order would cross", true, &emitter, None)
            .unwrap();
        let mut source = source(&instrument, OrderSide::Buy);
        source.status = VenueStatus::Canceled;
        source.fill_count_fp = FixedPoint(Decimal::ZERO);
        source.remaining_count_fp = FixedPoint(Decimal::ZERO);

        let recovered = state.source_order(&source).unwrap().unwrap();

        assert_eq!(recovered.status(), OrderStatus::Rejected);
        assert!(matches!(
            output.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Rejected(event)) if event.due_post_only
        ));
    }

    #[rstest]
    #[case(VenueStatus::Resting, Decimal::ZERO, Decimal::new(1, 2))]
    #[case(VenueStatus::Canceled, Decimal::new(75, 2), Decimal::ZERO)]
    #[case(VenueStatus::Executed, Decimal::new(75, 2), Decimal::ZERO)]
    fn venue_rejection_rejects_live_or_filled_order(
        #[case] status: VenueStatus,
        #[case] filled: Decimal,
        #[case] remaining: Decimal,
    ) {
        let instrument = instrument();
        let order = submitted(&instrument, OrderSide::Buy, "client-a");
        let id = order.client_order_id();
        let mut state = state(order, &instrument);
        let (emitter, _output) = emitter();
        state
            .reject_submission(id, "Post-only order would cross", true, &emitter, None)
            .unwrap();
        let mut source = source(&instrument, OrderSide::Buy);
        source.status = status;
        source.fill_count_fp = FixedPoint(filled);
        source.remaining_count_fp = FixedPoint(remaining);

        let error = state.source_order(&source).unwrap_err();

        assert_eq!(
            error.to_string(),
            "venue evidence conflicts with an unsent Kalshi order"
        );
    }

    #[rstest]
    fn not_sent_rejection_fences_conflicting_venue_identity() {
        let instrument = instrument();
        let order = submitted(&instrument, OrderSide::Buy, "client-a");
        let id = order.client_order_id();
        let mut state = state(order, &instrument);
        let (emitter, _output) = emitter();
        state
            .reject_submission(id, submit::NOT_SENT_REASON, false, &emitter, None)
            .unwrap();
        let rejected = state.orders[&id].order.clone();

        let event = OrderModifyDenied::new(
            rejected.trader_id(),
            rejected.strategy_id(),
            rejected.instrument_id(),
            rejected.client_order_id(),
            "closed order".into(),
            UUID4::new(),
            UnixNanos::from(rejected.ts_last().as_u64() + 1),
            UnixNanos::from(rejected.ts_last().as_u64() + 2),
            rejected.venue_order_id(),
            Some(emitter.account_id()),
            None,
        );

        let mut rejected = rejected;
        rejected.apply(OrderEventAny::ModifyDenied(event)).unwrap();
        state.restore(rejected);
        assert!(matches!(
            state.orders[&id].order.last_event(),
            OrderEventAny::ModifyDenied(_)
        ));
        let mut source = source(&instrument, OrderSide::Buy);
        source.status = VenueStatus::Canceled;
        source.fill_count_fp = FixedPoint(Decimal::ZERO);
        source.remaining_count_fp = FixedPoint(Decimal::ZERO);

        let error = state.source_order(&source).unwrap_err();

        assert_eq!(
            error.to_string(),
            "venue evidence conflicts with an unsent Kalshi order"
        );
    }

    #[rstest]
    fn admission_denial_cannot_replace_an_owned_submission() {
        let instrument = instrument();
        let submitted = submitted(&instrument, OrderSide::Buy, "client-a");
        let mut state = state(submitted.clone(), &instrument);
        let mut local = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .client_order_id("client-a".into())
            .quantity(Quantity::from("1.25"))
            .price(Price::from("0.600000"))
            .time_in_force(TimeInForce::Gtc)
            .build();
        let (emitter, mut output) = emitter();
        state
            .deny_submission(&mut local, "late local validation", &emitter, None)
            .unwrap();
        assert_eq!(local.status(), OrderStatus::Submitted);
        assert_eq!(state.orders[&local.client_order_id()].order, submitted);
        assert!(output.try_recv().is_err());
    }

    #[rstest]
    fn submission_ack_cannot_replace_venue_evidence() {
        let instrument = instrument();
        let order = submitted(&instrument, OrderSide::Buy, "ack-client");
        let id = order.client_order_id();
        let mut state = state(order, &instrument);
        let (emitter, mut output) = emitter();
        state.ledger.reserve(id, Decimal::new(62, 2)).unwrap();
        let held = state.ledger.balance().unwrap();
        let venue_id = VenueOrderId::from("ack-venue");
        state
            .acknowledge(
                id,
                venue_id,
                UnixNanos::from(3),
                Decimal::ZERO,
                &emitter,
                None,
            )
            .unwrap();
        let accepted = output.try_recv().unwrap();
        assert!(matches!(
            accepted,
            ExecutionEvent::Order(OrderEventAny::Accepted(_))
        ));
        state
            .acknowledge(
                id,
                venue_id,
                UnixNanos::from(4),
                Decimal::ZERO,
                &emitter,
                None,
            )
            .unwrap();
        assert_eq!(
            state
                .acknowledge(
                    id,
                    VenueOrderId::from("other-venue"),
                    UnixNanos::from(5),
                    Decimal::ZERO,
                    &emitter,
                    None,
                )
                .unwrap_err()
                .to_string(),
            "Kalshi acknowledgement order identity mismatch"
        );
        assert_eq!(
            state
                .reject_submission(id, "late failure", false, &emitter, None)
                .unwrap_err()
                .to_string(),
            "Kalshi submission already has venue evidence"
        );
        assert!(output.try_recv().is_err());
        assert_eq!(state.orders[&id].order.status(), OrderStatus::Accepted);
        assert_eq!(state.orders[&id].order.venue_order_id(), Some(venue_id));
        assert_eq!(state.ledger.balance().unwrap(), held);
    }

    #[rstest]
    #[case(OrderSide::Buy, "0.75")]
    #[case(OrderSide::Sell, "-0.75")]
    fn partial_fill_accepts_and_updates_before_filling_once(
        #[case] side: OrderSide,
        #[case] net: &str,
    ) {
        let instrument = instrument();
        let source = source(&instrument, side);
        let order = submitted(&instrument, side, "client-a");
        let mut state = state(order.clone(), &instrument);
        let (emitter, mut output) = emitter();
        let report = report(&source, &instrument, emitter.account_id());
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&report),
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            state.orders[&report.client_order_id.unwrap()]
                .order
                .venue_order_id(),
            None
        );
        state.apply_plans(vec![plan], &emitter).unwrap();
        let accepted = output.try_recv().unwrap();
        let updated = output.try_recv().unwrap();
        let filled = output.try_recv().unwrap();

        let ExecutionEvent::Order(OrderEventAny::Accepted(accepted)) = accepted else {
            panic!("expected acceptance");
        };

        let ExecutionEvent::Order(OrderEventAny::Updated(updated)) = updated else {
            panic!("expected update");
        };

        let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = filled else {
            panic!("expected fill");
        };

        assert_eq!(
            accepted,
            OrderAccepted::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id,
                order.client_order_id(),
                report.venue_order_id,
                emitter.account_id(),
                accepted.event_id,
                timestamp(&source.created_time).unwrap(),
                UnixNanos::from(543),
                false,
                None,
            )
        );
        assert_eq!(
            updated,
            OrderUpdated::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id,
                order.client_order_id(),
                Quantity::from("2.00"),
                updated.event_id,
                timestamp(&source.last_update_time).unwrap(),
                UnixNanos::from(543),
                true,
                Some(report.venue_order_id),
                Some(emitter.account_id()),
                Some(Price::from("0.600100")),
                None,
                None,
                false,
                None,
            )
        );
        assert_eq!(
            filled,
            OrderFilled::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id,
                order.client_order_id(),
                report.venue_order_id,
                emitter.account_id(),
                report.trade_id,
                side,
                OrderType::Limit,
                Quantity::from("0.75"),
                Price::from("0.600100"),
                Currency::USD(),
                LiquiditySide::Taker,
                filled.event_id,
                report.ts_event,
                UnixNanos::from(543),
                false,
                None,
                Some(report.commission),
                None,
                None,
            )
        );
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&report),
                &instrument,
                &emitter,
                UnixNanos::from(544),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        assert!(output.try_recv().is_err());
        assert_eq!(
            state.positions[&instrument.id],
            net.parse::<Decimal>().unwrap()
        );
        assert_eq!(
            state.orders[&report.client_order_id.unwrap()]
                .order
                .filled_qty(),
            Quantity::from("0.75")
        );
    }

    #[rstest]
    #[case::new_fill("fill-b", 1, true)]
    #[case::newer_than_order_snapshot("fill-b", 2, true)]
    #[case::replayed_fill("fill-a", 1, false)]
    #[case::accounted_elsewhere("fill-c", 1, false)]
    #[case::disputed_fill("fill-d", 1, false)]
    fn order_fill_coverage_counts_only_new_matching_fills(
        #[case] fill_id: &str,
        #[case] count: u32,
        #[case] covered: bool,
    ) {
        use nautilus_model::orders::stubs::{OrderFilledTestBuilder, TestOrderStubs};

        let instrument = instrument();
        let mut order = source(&instrument, OrderSide::Buy);
        order.fill_count_fp.0 = 2.into();
        let local = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .quantity(Quantity::from("3.00"))
            .price(Price::from("0.60"))
            .build();
        let mut context = TestOrderStubs::make_accepted_order(&local);
        let recorded = OrderFilledTestBuilder::new(&context, &instrument.into())
            .trade_id("fill-a".into())
            .last_qty(Quantity::from("1.00"))
            .build();
        context.apply(recorded).unwrap();

        let mut state = PrivateState::new();
        state.fills.add("fill-c".into());
        state
            .notice_fill(&serde_json::json!({
                "trade_id": "fill-d",
                "order_id": "order-b",
                "market_ticker": order.ticker,
            }))
            .unwrap();
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut fill: Fill = serde_json::from_value(fixtures["fills"]["fills"][0].clone()).unwrap();
        fill.fill_id = fill_id.into();
        fill.ticker = order.ticker.clone();
        fill.market_ticker = order.ticker.clone();
        fill.order_id = order.order_id.clone();
        fill.count_fp.0 = count.into();

        assert_eq!(
            state.order_fills_covered(&context, &order, std::iter::once(&fill)),
            covered
        );
    }

    #[rstest]
    #[case(false, "0.75")]
    #[case(true, "2.00")]
    fn cached_fill_is_accounted_without_routing_twice_and_survives_replay_eviction(
        #[case] terminal: bool,
        #[case] net: &str,
    ) {
        let net: Decimal = net.parse().unwrap();
        let instrument = instrument();
        let mut source = source(&instrument, OrderSide::Buy);
        if terminal {
            source.status = VenueStatus::Executed;
            source.fill_count_fp = FixedPoint(Decimal::from(2));
            source.remaining_count_fp = FixedPoint(Decimal::ZERO);
        }

        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        let (emitter, output) = emitter();
        let fill = report(&source, &instrument, emitter.account_id());
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&fill),
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();
        state.restore(plan.result);
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&fill),
                &instrument,
                &emitter,
                UnixNanos::from(544),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        for i in 0..100_001 {
            state.fills.add(TradeId::new(format!("other-{i}")));
        }

        state.invalidate_coverage();
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&fill),
                &instrument,
                &emitter,
                UnixNanos::from(545),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        assert_eq!(output.len(), 0);
        assert!(!state.fills.contains(&fill.trade_id));
        assert_eq!(state.positions[&instrument.id], net);
        assert_eq!(
            state.orders[&ClientOrderId::from("client-a")]
                .order
                .is_closed(),
            terminal
        );
    }

    #[rstest]
    fn repeated_fill_accounting_copy_keeps_recorded_terms() {
        let instrument = instrument();
        let source = source(&instrument, OrderSide::Buy);
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        let (emitter, output) = emitter();
        let recorded = report(&source, &instrument, emitter.account_id());
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&recorded),
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();
        let order = plan.result;
        let client_id = order.client_order_id();
        state.restore(order.clone());
        let net = Decimal::new(75, 2);
        assert_eq!(state.positions[&instrument.id], Decimal::ZERO);
        assert!(!state.report_covered(client_id, Some(recorded.trade_id), net));

        let received = FillReport {
            last_qty: Quantity::from("0.74"),
            last_px: Price::from("0.590000"),
            commission: Money::from_decimal_exact(Decimal::new(2, 6), Currency::USD()).unwrap(),
            liquidity_side: match recorded.liquidity_side {
                LiquiditySide::Maker => LiquiditySide::Taker,
                _ => LiquiditySide::Maker,
            },
            ts_event: UnixNanos::from(recorded.ts_event.as_u64() + 1),
            report_id: UUID4::new(),
            ts_init: UnixNanos::from(544),
            ..recorded
        };
        let fills = [received.clone()];
        state.compare_recovery_fills(client_id, order.events_ref().iter(), &fills);
        assert!(
            state
                .logged_fill_mismatches
                .as_ref()
                .unwrap()
                .contains(&recorded.trade_id)
        );

        let plan = state
            .plan_order(&source, &fills, &instrument, &emitter, received.ts_init)
            .unwrap()
            .unwrap();
        let [(event, accounting)] = plan.fresh.as_slice() else {
            panic!("expected exactly one accounting entry");
        };
        assert!(event.is_none());
        assert_eq!(accounting.last_qty, recorded.last_qty);
        assert_eq!(
            accounting,
            &FillReport {
                last_qty: recorded.last_qty,
                last_px: recorded.last_px,
                commission: recorded.commission,
                liquidity_side: recorded.liquidity_side,
                ts_event: recorded.ts_event,
                ..received
            }
        );
        assert_eq!(fills, [received]);

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut position: MarketPosition =
            serde_json::from_value(fixtures["positions"]["market_positions"][0].clone()).unwrap();
        position.ticker = instrument.id.symbol.to_string();
        position.position_fp = FixedPoint(net);
        let plans = [plan];
        let openings = state.openings(&plans, &[position], &[]).unwrap();
        assert_eq!(openings[&instrument.id], Decimal::ZERO);
        assert_eq!(
            state.preview(&plans, &openings, &[], &[]).unwrap()[&instrument.id],
            net
        );
        state.apply_plans(Vec::from(plans), &emitter).unwrap();
        assert_eq!(state.positions[&instrument.id], net);
        assert!(state.report_covered(client_id, Some(recorded.trade_id), net));
        assert!(output.is_empty());
    }

    #[rstest]
    #[case("0.75", "1")]
    #[case("-0.75", "0.42")]
    fn settlement_uses_exact_timestamp_without_inventing_a_fill(
        #[case] net: &str,
        #[case] value: &str,
    ) {
        let instrument = instrument();
        let mut state = PrivateState::new();
        state.positions.insert(instrument.id, net.parse().unwrap());
        state
            .positions_ts
            .insert(instrument.id, UnixNanos::from(123));
        let (emitter, mut output) = emitter();
        let value = value.parse().unwrap();
        let barrier = Arc::clone(&state.barrier);
        let mut barrier = barrier.lock().unwrap();
        assert_eq!(
            state
                .settle(
                    &instrument,
                    value,
                    UnixNanos::from(122),
                    UnixNanos::from(456),
                    &emitter,
                    &mut barrier,
                )
                .unwrap_err()
                .to_string(),
            "settlement precedes collected execution evidence"
        );
        state
            .settle(
                &instrument,
                value,
                UnixNanos::from(124),
                UnixNanos::from(456),
                &emitter,
                &mut barrier,
            )
            .unwrap();
        state
            .settle(
                &instrument,
                value,
                UnixNanos::from(124),
                UnixNanos::from(457),
                &emitter,
                &mut barrier,
            )
            .unwrap();

        let ExecutionEvent::Report(ExecutionReport::Position(actual)) = output.try_recv().unwrap()
        else {
            panic!("expected settlement position report");
        };

        let expected = PositionStatusReport::new(
            emitter.account_id(),
            instrument.id,
            PositionSide::Flat,
            Quantity::zero(instrument.size_precision),
            UnixNanos::from(124),
            UnixNanos::from(456),
            Some(actual.report_id),
            None,
            None,
        );

        assert_eq!(*actual, expected);
        assert_eq!(output.len(), 0);
        assert_eq!(state.positions[&instrument.id], Decimal::ZERO);
        assert_eq!(state.positions_ts[&instrument.id], UnixNanos::from(124));
    }

    #[rstest]
    fn invalid_fee_or_identity_remains_replayable_and_failed_routing_does_not_advance_context() {
        let instrument = instrument();
        let source = source(&instrument, OrderSide::Buy);
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        let (emitter, output) = emitter();
        let valid = report(&source, &instrument, emitter.account_id());
        let mut invalid = valid.clone();
        invalid.commission =
            Money::from_decimal_exact(Decimal::new(-1, 6), Currency::USD()).unwrap();
        assert!(
            state
                .plan_order(
                    &source,
                    &[invalid],
                    &instrument,
                    &emitter,
                    UnixNanos::from(543)
                )
                .is_err()
        );
        let mut invalid = valid.clone();
        invalid.venue_order_id = VenueOrderId::from("wrong-order");
        assert!(
            state
                .plan_order(
                    &source,
                    &[invalid],
                    &instrument,
                    &emitter,
                    UnixNanos::from(543)
                )
                .is_err()
        );
        assert!(!state.fills.contains(&valid.trade_id));
        drop(output);
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&valid),
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();
        assert!(state.apply_plans(vec![plan], &emitter).is_err());
        assert_eq!(
            state.orders[&valid.client_order_id.unwrap()].order.status(),
            OrderStatus::Submitted
        );
        assert!(!state.fills.contains(&valid.trade_id));
        let (emitter, mut output) = self::emitter();
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&valid),
                &instrument,
                &emitter,
                UnixNanos::from(544),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        assert_eq!(output.len(), 3);
        assert!(output.try_recv().is_ok());
        assert!(state.fills.contains(&valid.trade_id));
    }

    #[rstest]
    fn malformed_terminal_counts_and_unknown_outcomes_do_not_release_or_reject() {
        let instrument = instrument();
        let mut source = source(&instrument, OrderSide::Buy);
        let state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        let (emitter, output) = emitter();
        let valid = report(&source, &instrument, emitter.account_id());
        source.status = VenueStatus::Executed;
        assert_eq!(
            state
                .plan_order(
                    &source,
                    std::slice::from_ref(&valid),
                    &instrument,
                    &emitter,
                    UnixNanos::from(543)
                )
                .err()
                .unwrap()
                .to_string(),
            "invalid executed order counts"
        );
        source.status = VenueStatus::Unknown;
        let plan = state
            .plan_order(
                &source,
                &[valid],
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();
        assert!(!plan.mapped);
        assert!(state.check_amendments(&[plan]).is_err());
        assert_eq!(
            state.orders[&ClientOrderId::from("client-a")]
                .order
                .status(),
            OrderStatus::Submitted
        );
        assert_eq!(output.len(), 0);
    }

    #[rstest]
    #[case::buy_open(OrderSide::Buy, "0", "0.75")]
    #[case::sell_open(OrderSide::Sell, "0", "-0.75")]
    #[case::sell_reduce(OrderSide::Sell, "1", "0.25")]
    #[case::buy_reduce(OrderSide::Buy, "-1", "-0.25")]
    fn unresolved_change_applies_fills_once_without_resolving_the_command(
        #[case] side: OrderSide,
        #[case] opening: &str,
        #[case] position: &str,
        #[values(false, true)] mapped: bool,
    ) {
        let instrument = instrument();
        let order = submitted(&instrument, side, "client-a");
        let id = order.client_order_id();
        let mut state = state(order, &instrument);
        state
            .positions
            .insert(instrument.id, opening.parse().unwrap());
        let command_id = UUID4::new();
        state.mutations.insert(
            id,
            PendingMutation {
                command_id,
                causation_id: command_id,
                started: UnixNanos::from(2),
                dispatched: true,
                acknowledgement: None,
                terms: Some((Quantity::from("3.00"), Price::from("0.600000"))),
            },
        );

        let mut source = source(&instrument, side);

        source.status = if mapped {
            VenueStatus::Resting
        } else {
            VenueStatus::Unknown
        };

        let (emitter, mut output) = emitter();
        let mut fill = report(&source, &instrument, emitter.account_id());
        fill.commission = Money::from_decimal_exact(Decimal::new(1, 6), Currency::USD()).unwrap();

        for replay in 0..2 {
            let plan = state
                .plan_order(
                    &source,
                    std::slice::from_ref(&fill),
                    &instrument,
                    &emitter,
                    UnixNanos::from(543),
                )
                .unwrap()
                .unwrap();
            assert_eq!(
                state
                    .check_settlements(
                        std::slice::from_ref(&plan),
                        &[Settlement {
                            instrument_id: instrument.id,
                            value: Decimal::ONE,
                            ts_event: UnixNanos::from(544),
                            net: None
                        }],
                        &[],
                    )
                    .unwrap_err()
                    .to_string(),
                if mapped {
                    "settlement has unresolved orders"
                } else {
                    "settlement has unmapped order evidence"
                }
            );
            let positions = state
                .preview(std::slice::from_ref(&plan), &state.positions, &[], &[])
                .unwrap();
            assert_eq!(
                positions[&instrument.id],
                position.parse::<Decimal>().unwrap()
            );
            state.apply_plans(vec![plan], &emitter).unwrap();
            assert_eq!(
                state.positions[&instrument.id],
                position.parse::<Decimal>().unwrap()
            );
            assert_eq!(state.mutations[&id].command_id, command_id);
            assert_eq!(
                output.len(),
                if replay == 0 {
                    if mapped { 3 } else { 2 }
                } else {
                    0
                }
            );

            while output.try_recv().is_ok() {}
        }
    }

    #[rstest]
    fn unmapped_quantity_change_waits_without_resolving_commands(
        #[values(false, true)] amendment: bool,
        #[values(false, true)] fresh_claim: bool,
        #[values(0, 1)] filled: u32,
    ) {
        let instrument = instrument();
        let mut order = submitted(&instrument, OrderSide::Buy, "client-a");
        let id = order.client_order_id();
        let mut source = source(&instrument, OrderSide::Buy);
        order
            .apply(OrderEventAny::Accepted(OrderAccepted::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id,
                id,
                VenueOrderId::from(source.order_id.as_str()),
                order.account_id().unwrap(),
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(2),
                false,
                None,
            )))
            .unwrap();
        let command_id = UUID4::new();

        if amendment {
            let pending = OrderPendingUpdate::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id,
                id,
                order.account_id(),
                UUID4::new(),
                UnixNanos::from(3),
                UnixNanos::from(3),
                false,
                order.venue_order_id(),
                None,
                Some(command_id),
            );

            order.apply(OrderEventAny::PendingUpdate(pending)).unwrap();
        } else {
            let pending = OrderPendingCancel::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id,
                id,
                order.account_id(),
                UUID4::new(),
                UnixNanos::from(3),
                UnixNanos::from(3),
                false,
                order.venue_order_id(),
                Some(command_id),
            );

            order.apply(OrderEventAny::PendingCancel(pending)).unwrap();
        }

        let mut state = state(order.clone(), &instrument);
        if fresh_claim {
            state.mutations.insert(
                id,
                PendingMutation {
                    command_id,
                    causation_id: command_id,
                    started: UnixNanos::from(3),
                    dispatched: true,
                    acknowledgement: None,
                    terms: amendment.then_some((Quantity::from("3.00"), Price::from("0.700000"))),
                },
            );
        }

        let (emitter, mut output) = emitter();
        source.status = VenueStatus::Unknown;
        source.fill_count_fp = FixedPoint(Decimal::from(filled));
        source.remaining_count_fp = FixedPoint(Decimal::from(3 - filled));

        let fills = if filled == 0 {
            vec![]
        } else {
            vec![report(&source, &instrument, emitter.account_id())]
        };

        let before = state.ledger.balance().unwrap();
        assert_eq!(
            state
                .plan_order(&source, &fills, &instrument, &emitter, UnixNanos::from(543))
                .unwrap_err()
                .to_string(),
            "Kalshi fills require authoritative order quantity"
        );
        assert_eq!(state.orders[&id].order, order);
        assert_eq!(
            state.orders[&id].order.has_pending_update_command(),
            amendment
        );
        assert_eq!(
            state.orders[&id].order.has_pending_cancel_command(),
            !amendment
        );
        assert_eq!(state.ledger.balance().unwrap(), before);
        assert_eq!(state.positions[&instrument.id], Decimal::ZERO);
        assert_eq!(
            state.mutations.get(&id).map(|pending| pending.command_id),
            fresh_claim.then_some(command_id)
        );
        assert!(output.try_recv().is_err());
    }

    #[rstest]
    fn unknown_quantity_boundary_waits_for_authoritative_terms(
        #[values(false, true)] restored: bool,
    ) {
        let instrument = instrument();
        let mut order = submitted(&instrument, OrderSide::Buy, "client-a");
        let id = order.client_order_id();
        let command_id = UUID4::new();

        if restored {
            let venue = source(&instrument, OrderSide::Buy);
            order
                .apply(OrderEventAny::Accepted(OrderAccepted::new(
                    order.trader_id(),
                    order.strategy_id(),
                    instrument.id,
                    id,
                    VenueOrderId::from(venue.order_id.as_str()),
                    order.account_id().unwrap(),
                    UUID4::new(),
                    UnixNanos::from(2),
                    UnixNanos::from(2),
                    false,
                    None,
                )))
                .unwrap();

            let pending = OrderPendingUpdate::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id,
                id,
                order.account_id(),
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(2),
                false,
                order.venue_order_id(),
                None,
                Some(command_id),
            );

            order.apply(OrderEventAny::PendingUpdate(pending)).unwrap();
        }

        let mut state = state(order.clone(), &instrument);
        let (emitter, mut output) = emitter();

        if !restored {
            state.mutations.insert(
                id,
                PendingMutation {
                    command_id,
                    causation_id: command_id,
                    started: UnixNanos::from(2),
                    dispatched: true,
                    acknowledgement: None,
                    terms: Some((Quantity::from("3.00"), Price::from("0.600000"))),
                },
            );
        }

        let mut source = source(&instrument, OrderSide::Buy);
        source.status = VenueStatus::Unknown;
        source.fill_count_fp = FixedPoint(Decimal::from(2));
        source.remaining_count_fp = FixedPoint(Decimal::ZERO);
        let fill = report(&source, &instrument, emitter.account_id());
        let before = state.ledger.balance().unwrap();
        assert_eq!(
            state
                .plan_order(
                    &source,
                    std::slice::from_ref(&fill),
                    &instrument,
                    &emitter,
                    UnixNanos::from(543)
                )
                .unwrap_err()
                .to_string(),
            "Kalshi fills require authoritative order quantity"
        );
        assert_eq!(state.orders[&id].order, order);
        assert_eq!(state.positions[&instrument.id], Decimal::ZERO);
        assert_eq!(state.ledger.balance().unwrap(), before);

        if restored {
            assert!(!state.mutations.contains_key(&id));
        } else {
            assert_eq!(state.mutations[&id].command_id, command_id);
        }

        assert!(output.try_recv().is_err());
        source.status = VenueStatus::Resting;
        source.remaining_count_fp = FixedPoint(Decimal::ONE);
        let plan = state
            .plan_order(
                &source,
                &[fill],
                &instrument,
                &emitter,
                UnixNanos::from(544),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        let current = &state.orders[&id].order;
        assert_eq!(current.quantity(), Quantity::from("3.00"));
        assert_eq!(current.filled_qty(), Quantity::from("2.00"));
        assert_eq!(current.leaves_qty(), Quantity::from("1.00"));
        assert_eq!(current.status(), OrderStatus::PartiallyFilled);
        assert_eq!(state.positions[&instrument.id], Decimal::from(2));

        if restored {
            assert!(!state.mutations.contains_key(&id));
        } else {
            assert_eq!(state.mutations[&id].command_id, command_id);
        }

        assert_eq!(output.len(), if restored { 2 } else { 3 });
    }

    #[rstest]
    fn active_ownership_survives_replay_eviction_and_reconnect() {
        let instrument = instrument();
        let order = submitted(&instrument, OrderSide::Buy, "client-a");
        let id = order.client_order_id();
        let mut state = state(order, &instrument);
        let source = source(&instrument, OrderSide::Buy);
        let retained = TradeId::from("retained-fill");
        state.fills.add(retained);
        for i in 0..100_001 {
            state.fills.add(TradeId::new(format!("other-{i}")));
        }

        state.invalidate_coverage();
        assert!(!state.fills.contains(&retained));
        assert_eq!(
            state
                .source_order(&source)
                .unwrap()
                .unwrap()
                .client_order_id(),
            id
        );
        assert_eq!(state.orders[&id].order.status(), OrderStatus::Submitted);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn reconnect_replays_fills_in_time_order_across_orders(#[case] tied: bool) {
        let instrument = instrument();
        let close = submitted(&instrument, OrderSide::Sell, "client-z");
        let reopen = submitted(&instrument, OrderSide::Buy, "client-a");
        let mut state = state(close, &instrument);
        state.restore(reopen);
        state.positions.insert(instrument.id, Decimal::ONE);
        let (emitter, mut output) = emitter();
        let mut closing = source(&instrument, OrderSide::Sell);
        closing.order_id = "z-close".into();
        closing.client_order_id = "client-z".into();
        let mut opening = source(&instrument, OrderSide::Buy);
        opening.order_id = "a-open".into();
        let mut close_fill = report(&closing, &instrument, emitter.account_id());
        close_fill.trade_id = TradeId::from("fill-z-close");
        let mut open_fill = report(&opening, &instrument, emitter.account_id());
        open_fill.trade_id = TradeId::from("fill-a-open");
        open_fill.ts_event = UnixNanos::from(close_fill.ts_event.as_u64() + u64::from(!tied));
        let opening = state
            .plan_order(
                &opening,
                &[open_fill],
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();
        let closing = state
            .plan_order(
                &closing,
                &[close_fill],
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![opening, closing], &emitter).unwrap();
        let mut actual = Vec::new();

        while let Ok(event) = output.try_recv() {
            if let ExecutionEvent::Order(OrderEventAny::Filled(event)) = event {
                actual.push(event.trade_id);
            }
        }

        assert_eq!(
            actual,
            if tied {
                vec![TradeId::from("fill-a-open"), TradeId::from("fill-z-close")]
            } else {
                vec![TradeId::from("fill-z-close"), TradeId::from("fill-a-open")]
            }
        );
        assert_eq!(state.positions[&instrument.id], Decimal::ONE);
    }

    #[rstest]
    fn full_fill_and_stale_terminal_replay_preserve_the_completed_order() {
        let instrument = instrument();
        let mut source = source(&instrument, OrderSide::Buy);
        source.status = VenueStatus::Executed;
        source.fill_count_fp = FixedPoint(Decimal::from(2));
        source.remaining_count_fp = FixedPoint(Decimal::ZERO);
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        let (emitter, mut output) = emitter();
        let mut fill = report(&source, &instrument, emitter.account_id());
        fill.ts_event = UnixNanos::from(fill.ts_event.as_u64() + 1);
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&fill),
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        assert_eq!(output.len(), 3);

        while output.try_recv().is_ok() {}
        let mut stale = source.clone();
        stale.status = VenueStatus::Canceled;
        stale.fill_count_fp = FixedPoint(Decimal::ZERO);
        stale.last_update_time = source.created_time.clone();
        assert!(
            state
                .plan_order(&stale, &[], &instrument, &emitter, UnixNanos::from(544))
                .unwrap()
                .is_none()
        );
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&fill),
                &instrument,
                &emitter,
                UnixNanos::from(545),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        let venue_id = VenueOrderId::new_checked(&source.order_id).unwrap();
        state
            .acknowledge(
                ClientOrderId::from("client-a"),
                venue_id,
                UnixNanos::from(546),
                source.fill_count_fp.0,
                &emitter,
                None,
            )
            .unwrap();
        assert!(!state.notices_orders.contains_key(&venue_id));
        assert!(output.try_recv().is_err());
        assert!(
            state.orders[&ClientOrderId::from("client-a")]
                .order
                .is_closed()
        );
        assert_eq!(
            state
                .orders
                .get(&ClientOrderId::from("client-a"))
                .unwrap()
                .order
                .status(),
            OrderStatus::Filled
        );
        assert_eq!(state.positions[&instrument.id], Decimal::from(2));
    }

    #[rstest]
    #[case(true)]
    #[case(false)]
    fn external_cached_metadata_routes_reports_and_applies_position_evidence_once(
        #[case] acknowledged: bool,
    ) {
        let instrument = instrument();
        let source = source(&instrument, OrderSide::Buy);
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from("client-a"))
            .strategy_id(StrategyId::external())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("2.00"))
            .price(Price::from("0.600100"))
            .time_in_force(TimeInForce::Gtc)
            .build();

        let accepted = OrderAccepted::new(
            order.trader_id(),
            order.strategy_id(),
            instrument.id,
            order.client_order_id(),
            VenueOrderId::from("order-a"),
            AccountId::from("KALSHI-007"),
            UUID4::new(),
            timestamp(&source.created_time).unwrap(),
            UnixNanos::from(9),
            false,
            None,
        );

        if acknowledged {
            order.apply(OrderEventAny::Accepted(accepted)).unwrap();
        }

        let mut state = state(order, &instrument);
        let (emitter, mut output) = emitter();
        let fill = report(&source, &instrument, emitter.account_id());
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&fill),
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();

        if !acknowledged {
            let ExecutionEvent::Report(ExecutionReport::OrderWithFills(before, fills)) =
                output.try_recv().unwrap()
            else {
                panic!("expected external acceptance report before fill");
            };

            assert_eq!(before.order_status, OrderStatus::Accepted);
            assert_eq!(before.filled_qty, Quantity::from("0.00"));
            assert_eq!(before.quantity, Quantity::from("2.00"));
            assert_eq!(before.price, Some(fill.last_px));
            assert_eq!(before.client_order_id, fill.client_order_id);
            assert_eq!(before.venue_order_id, fill.venue_order_id);
            assert_eq!(fills, Vec::new());
        }

        let ExecutionEvent::Report(ExecutionReport::Fill(actual)) = output.try_recv().unwrap()
        else {
            panic!("expected external fill report");
        };

        assert_eq!(*actual, fill);

        let ExecutionEvent::Report(ExecutionReport::OrderWithFills(order, fills)) =
            output.try_recv().unwrap()
        else {
            panic!("expected external snapshot report");
        };

        assert_eq!(order.order_status, OrderStatus::PartiallyFilled);
        assert_eq!(order.filled_qty, Quantity::from("0.75"));
        assert_eq!(order.quantity, Quantity::from("2.00"));
        assert_eq!(order.client_order_id, Some(ClientOrderId::from("client-a")));
        assert_eq!(order.price, Some(fill.last_px));
        assert_eq!(fills, Vec::new());
        assert!(output.try_recv().is_err());
        let plan = state
            .plan_order(
                &source,
                &[fill],
                &instrument,
                &emitter,
                UnixNanos::from(544),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(state.positions[&instrument.id], "0.75".parse().unwrap());
    }

    #[rstest]
    fn resting_order_plan_retains_its_fill_lookback() {
        let instrument = instrument();
        let (emitter, _) = emitter();
        let state = PrivateState::new();
        let mut source = source(&instrument, OrderSide::Buy);
        source.status = VenueStatus::Resting;
        source.fill_count_fp = FixedPoint(Decimal::ZERO);
        source.remaining_count_fp = FixedPoint(Decimal::ONE);
        source.initial_count_fp = FixedPoint(Decimal::ONE);
        let started_at = UnixNanos::from(100);
        let collected_at = UnixNanos::from(200);
        let order = state
            .recovery_order(&source, &instrument, &emitter, started_at)
            .unwrap()
            .unwrap();

        let fills = RecoveryFills::new(order.client_order_id(), order.events_ref().iter(), &[]);
        let plan = state
            .plan_recovered_order(
                &source,
                &fills,
                &instrument,
                &emitter,
                collected_at,
                order.clone(),
            )
            .unwrap()
            .unwrap();

        assert_eq!(plan.result.ts_init(), started_at);
        assert_eq!(plan.external.unwrap().ts_init, collected_at);
    }

    #[rstest]
    #[case::buy(false, true, OrderSide::Buy, "0.75")]
    #[case::partial(false, false, OrderSide::Buy, "0.75")]
    #[case::sell_without_client_id(true, true, OrderSide::Sell, "-0.75")]
    fn unknown_external_recovery_preserves_core_economics_and_owned_context(
        #[case] empty_id: bool,
        #[case] terminal: bool,
        #[case] side: OrderSide,
        #[case] net: &str,
    ) {
        use nautilus_live::testing::ExecutionHarness;
        use nautilus_model::{accounts::AccountAny, events::AccountState};

        let instrument = instrument();
        let (emitter, mut output) = emitter();

        let harness = ExecutionHarness::new(
            emitter.trader_id(),
            "KALSHI".into(),
            emitter.account_id(),
            instrument.clone().into(),
        );

        let account = AccountState::new(
            emitter.account_id(),
            AccountType::Cash,
            Vec::new(),
            Vec::new(),
            true,
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
            Some(Currency::USD()),
        );

        harness
            .cache()
            .borrow_mut()
            .add_account(AccountAny::from(account))
            .unwrap();
        let owned = submitted(&instrument, side, "owned-order");
        harness
            .cache()
            .borrow_mut()
            .add_order(owned.clone(), None, Some(harness.client_id()), false)
            .unwrap();
        let mut state = state(owned.clone(), &instrument);
        let mut owned_source = source(&instrument, side);
        owned_source.client_order_id = "owned-order".into();
        owned_source.order_id = "owned-venue-order".into();
        assert_eq!(
            state
                .recovery_order(&owned_source, &instrument, &emitter, UnixNanos::from(543))
                .unwrap(),
            Some(owned.clone())
        );

        let mut source = source(&instrument, side);
        if terminal {
            source.status = VenueStatus::Executed;
            source.remaining_count_fp = FixedPoint(Decimal::ZERO);
        }

        if empty_id {
            source.client_order_id.clear();
        }

        let id = ClientOrderId::from(if empty_id { "order-a" } else { "client-a" });
        let mut fill = report(&source, &instrument, emitter.account_id());
        fill.client_order_id = Some(id);

        for iteration in 0..2 {
            let plan = state
                .plan_order(
                    &source,
                    std::slice::from_ref(&fill),
                    &instrument,
                    &emitter,
                    UnixNanos::from(543 + iteration),
                )
                .unwrap()
                .unwrap();
            state.apply_plans(vec![plan], &emitter).unwrap();
            let mut fill_reports = 0;

            while let Ok(event) = output.try_recv() {
                let ExecutionEvent::Report(report) = event else {
                    panic!("external recovery emitted owned order event")
                };

                if let ExecutionReport::Fill(actual) = &report {
                    assert_eq!(actual.as_ref(), &fill);
                    fill_reports += 1;
                }

                harness
                    .exec_engine()
                    .borrow_mut()
                    .reconcile_execution_report(&report);
            }

            assert_eq!(fill_reports, usize::from(iteration == 0));
        }

        let cache = harness.cache().borrow();
        let external = cache.order(&id).unwrap();
        assert_eq!(external.strategy_id(), StrategyId::external());
        assert_eq!(
            external.status(),
            if terminal {
                OrderStatus::Filled
            } else {
                OrderStatus::PartiallyFilled
            }
        );
        assert_eq!(
            external.quantity(),
            Quantity::from(if terminal { "0.75" } else { "2.00" })
        );
        assert_eq!(external.filled_qty(), Quantity::from("0.75"));
        assert_eq!(external.trade_ids(), vec![&fill.trade_id]);
        assert_eq!(external.time_in_force(), TimeInForce::Gtc);
        assert!(!external.is_post_only());
        assert!(!external.is_reduce_only());
        assert_eq!(
            cache.order(&owned.client_order_id()).unwrap().cloned(),
            owned
        );
        let positions = cache.positions_open(
            None,
            Some(&instrument.id),
            None,
            Some(&emitter.account_id()),
            None,
        );
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].signed_decimal_qty(), net.parse().unwrap());
        assert_eq!(positions[0].commissions(), vec![fill.commission]);
        assert_eq!(
            positions[0].trade_ids,
            [fill.trade_id].into_iter().collect()
        );
        assert_eq!(state.positions[&instrument.id], net.parse().unwrap());
    }

    #[rstest]
    fn external_local_identity_cannot_replace_an_owned_order() {
        let instrument = instrument();
        let owned = submitted(&instrument, OrderSide::Buy, "order-a");
        let state = state(owned.clone(), &instrument);
        let (emitter, mut output) = emitter();
        let mut source = source(&instrument, OrderSide::Buy);
        source.client_order_id.clear();
        let error = state
            .recovery_order(&source, &instrument, &emitter, UnixNanos::from(543))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "recovered order identity conflicts with an existing order"
        );
        assert_eq!(state.orders[&owned.client_order_id()].order, owned);
        assert!(output.try_recv().is_err());
    }

    #[rstest]
    #[case(OrderStatus::Accepted, false, "0")]
    #[case(OrderStatus::Accepted, true, "0")]
    #[case(OrderStatus::Canceled, false, "0")]
    #[case(OrderStatus::Canceled, true, "0")]
    #[case(OrderStatus::PartiallyFilled, false, "0.75")]
    #[case(OrderStatus::PartiallyFilled, true, "0.75")]
    fn restore_preserves_execution_progress_when_timestamps_tie(
        #[case] progressed_status: OrderStatus,
        #[case] cached_ahead: bool,
        #[case] net: &str,
    ) {
        let instrument = instrument();
        let mut source = source(&instrument, OrderSide::Buy);
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        let id = ClientOrderId::from("client-a");
        let ts_event = state.orders[&id].order.ts_last();
        let timestamp = jiff::Timestamp::from_nanosecond(i128::from(ts_event.as_u64())).unwrap();
        source.created_time = Field::Value(timestamp);
        source.last_update_time = Field::Value(timestamp);
        if progressed_status != OrderStatus::PartiallyFilled {
            source.fill_count_fp = FixedPoint(Decimal::ZERO);
            source.remaining_count_fp = FixedPoint(Decimal::from(2));
        }

        if progressed_status == OrderStatus::Canceled {
            source.status = VenueStatus::Canceled;
        }

        let (emitter, mut output) = emitter();

        if progressed_status != OrderStatus::Accepted {
            state
                .acknowledge(
                    id,
                    source.order_id.as_str().into(),
                    ts_event,
                    Decimal::ZERO,
                    &emitter,
                    None,
                )
                .unwrap();
        }

        let lagging = state.orders[&id].order.clone();

        let fills = if progressed_status == OrderStatus::PartiallyFilled {
            let mut fill = report(&source, &instrument, emitter.account_id());
            fill.ts_event = ts_event;
            vec![fill]
        } else {
            Vec::new()
        };

        let plan = state
            .plan_order(&source, &fills, &instrument, &emitter, UnixNanos::from(543))
            .unwrap()
            .unwrap();
        let progressed = plan.result.clone();
        assert_eq!(lagging.ts_last(), progressed.ts_last());

        if cached_ahead {
            state.restore(progressed.clone());
        } else {
            state.apply_plans(vec![plan], &emitter).unwrap();
            state.restore(lagging);
        }

        assert_eq!(state.orders[&id].order, progressed);

        while output.try_recv().is_ok() {}
        let plan = state
            .plan_order(&source, &fills, &instrument, &emitter, UnixNanos::from(544))
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        assert_eq!(state.orders[&id].order.status(), progressed_status);
        assert_eq!(
            state.positions[&instrument.id],
            net.parse::<Decimal>().unwrap()
        );
        assert_eq!(output.len(), 0);
    }

    #[rstest]
    fn new_cached_completed_accounting_rebases_without_applying_cached_fill_again() {
        let instrument = instrument();
        let mut source = source(&instrument, OrderSide::Buy);
        source.status = VenueStatus::Executed;
        source.fill_count_fp = FixedPoint(Decimal::from(2));
        source.remaining_count_fp = FixedPoint(Decimal::ZERO);
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        let (emitter, mut output) = emitter();
        let fill = report(&source, &instrument, emitter.account_id());
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&fill),
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();
        let cached = plan.result.clone();
        state.apply_plans(vec![plan], &emitter).unwrap();

        while output.try_recv().is_ok() {}
        state
            .ledger
            .refresh("98.799899".parse().unwrap(), HashMap::new())
            .unwrap();
        state.orders.clear();
        state.bindings.clear();
        state.fills.clear();
        state.restore(cached);
        let plan = state
            .plan_order(
                &source,
                &[fill],
                &instrument,
                &emitter,
                UnixNanos::from(544),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        assert_eq!(state.positions[&instrument.id], Decimal::from(2));
        assert_eq!(output.len(), 0);
    }

    #[rstest]
    fn cached_positions_seed_once_until_an_accounting_rebase() {
        let instrument = instrument();
        let mut state = PrivateState::new();
        let cached = vec![
            (instrument.id, Decimal::new(275, 2), UnixNanos::from(123)),
            (instrument.id, Decimal::new(-75, 2), UnixNanos::from(125)),
        ];
        state.seed_positions(cached.clone()).unwrap();
        state.seed_positions(cached).unwrap();
        assert!(state.ledger.total_is_unknown());
        assert_eq!(
            state.positions,
            HashMap::from([(instrument.id, Decimal::from(2))])
        );
        assert_eq!(
            state.positions_ts,
            HashMap::from([(instrument.id, UnixNanos::from(125))])
        );
        state.rebase();
        state
            .seed_positions([(instrument.id, Decimal::new(75, 2), UnixNanos::from(126))])
            .unwrap();
        assert_eq!(
            state.positions,
            HashMap::from([(instrument.id, Decimal::new(75, 2))])
        );
        assert_eq!(
            state.positions_ts,
            HashMap::from([(instrument.id, UnixNanos::from(126))])
        );
    }

    #[rstest]
    fn failed_initial_settlement_preview_keeps_the_opening_net_and_is_retryable() {
        let instrument = instrument();
        let mut state = PrivateState::new();
        state
            .seed_positions([(instrument.id, Decimal::new(75, 2), UnixNanos::from(123))])
            .unwrap();

        let settlement = |ts_event| Settlement {
            instrument_id: instrument.id,
            value: Decimal::ONE,
            ts_event: UnixNanos::from(ts_event),
            net: None,
        };

        let settlements = [settlement(124)];

        let openings = state.openings(&[], &[], &settlements).unwrap();
        assert_eq!(
            state
                .preview(&[], &openings, &[settlement(122)], &[])
                .unwrap_err()
                .to_string(),
            "settlement precedes collected execution evidence"
        );
        assert_eq!(state.positions, openings);
        assert_eq!(state.positions_ts[&instrument.id], UnixNanos::from(123));
        let projected = state.preview(&[], &openings, &settlements, &[]).unwrap();
        assert_eq!(projected[&instrument.id], Decimal::ZERO);
        assert!(state.ledger.total_is_unknown());
        assert_eq!(state.positions, openings);
    }

    #[rstest]
    fn late_fill_after_cancellation_uses_the_retained_owned_context() {
        let instrument = instrument();
        let mut source = source(&instrument, OrderSide::Buy);
        source.status = VenueStatus::Canceled;
        source.remaining_count_fp = FixedPoint(Decimal::ZERO);
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        let (emitter, mut output) = emitter();
        let first = report(&source, &instrument, emitter.account_id());
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&first),
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();

        while output.try_recv().is_ok() {}
        let stale = source.clone();
        source.status = VenueStatus::Executed;
        source.fill_count_fp = FixedPoint(Decimal::from(2));
        source.last_update_time = Field::Value("2026-10-16T08:08:08.800000008Z".parse().unwrap());
        let mut late = first.clone();
        late.trade_id = TradeId::from("late-fill");
        late.last_qty = Quantity::from("1.25");
        late.ts_event = UnixNanos::from(first.ts_event.as_u64() + 1);
        let plan = state
            .plan_order(
                &source,
                &[first, late.clone()],
                &instrument,
                &emitter,
                UnixNanos::from(544),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        assert!(
            matches!(output.try_recv().unwrap(), ExecutionEvent::Order(OrderEventAny::Filled(event)) if event.trade_id == late.trade_id && event.last_qty == late.last_qty && event.client_order_id == ClientOrderId::from("client-a"))
        );
        assert_eq!(output.len(), 0);
        assert_eq!(
            state
                .orders
                .get(&ClientOrderId::from("client-a"))
                .unwrap()
                .order
                .status(),
            OrderStatus::Filled
        );
        assert_eq!(state.positions[&instrument.id], Decimal::from(2));
        assert!(
            state
                .plan_order(&stale, &[], &instrument, &emitter, UnixNanos::from(545))
                .unwrap()
                .is_none()
        );
    }

    #[rstest]
    #[case::order_notice(true)]
    #[case::fill_notice(false)]
    fn canceled_order_waits_for_its_own_notified_fills(#[case] order_notice: bool) {
        let instrument = instrument();
        let mut lagging = source(&instrument, OrderSide::Buy);
        lagging.status = VenueStatus::Canceled;
        lagging.remaining_count_fp = FixedPoint(Decimal::ZERO);
        let mut complete = lagging.clone();
        complete.fill_count_fp = FixedPoint(Decimal::new(125, 2));
        let mut other = lagging.clone();
        other.order_id = "order-b".to_string();
        other.client_order_id = "client-b".to_string();
        other.fill_count_fp = FixedPoint(Decimal::ZERO);
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        state.restore(submitted(&instrument, OrderSide::Buy, "client-b"));
        let (emitter, _output) = emitter();
        let first = report(&lagging, &instrument, emitter.account_id());
        let mut second = first.clone();
        second.trade_id = TradeId::from("fill-b");
        second.last_qty = Quantity::from("0.50");
        second.ts_event = UnixNanos::from(first.ts_event.as_u64() + 1);
        let messages: Value =
            serde_json::from_str(include_str!("../../test_data/websocket_messages.json")).unwrap();

        if order_notice {
            let mut notice = messages["order_updated_payload"].clone();
            notice["order_id"] = serde_json::json!(lagging.order_id);
            notice["fill_count_fp"] = serde_json::json!("1.25");
            state.notice_order(&notice, false, None).unwrap();
        } else {
            let mut notice = messages["fill_native"]["msg"].clone();
            notice["trade_id"] = serde_json::json!(second.trade_id.as_str());
            notice["fill_id"] = serde_json::json!(second.trade_id.as_str());
            notice["order_id"] = serde_json::json!(lagging.order_id);
            notice["market_ticker"] = serde_json::json!(lagging.ticker);
            state.notice_fill(&notice).unwrap();
        }

        let plan = |source: &VenueOrder, fills: &[FillReport]| {
            state
                .plan_order(source, fills, &instrument, &emitter, UnixNanos::from(543))
                .unwrap()
                .unwrap()
        };

        let trades = |plan: &OrderPlan| {
            plan.fresh
                .iter()
                .map(|(_, fill)| fill.trade_id)
                .collect::<Vec<_>>()
        };

        let held = plan(&lagging, std::slice::from_ref(&first));
        let unrelated = plan(&other, &[]);
        let covered = plan(&complete, &[first.clone(), second.clone()]);

        assert_eq!(trades(&held), [first.trade_id]);
        assert!(held.after.is_empty());
        assert_eq!(held.result.status(), OrderStatus::PartiallyFilled);
        assert!(matches!(
            unrelated.after.as_slice(),
            [OrderEventAny::Canceled(_)]
        ));
        assert_eq!(trades(&covered), [first.trade_id, second.trade_id]);
        assert!(matches!(
            covered.after.as_slice(),
            [OrderEventAny::Canceled(_)]
        ));
    }

    #[rstest]
    #[case::covered("0.75", OrderStatus::Canceled)]
    #[case::held("1.25", OrderStatus::PartiallyFilled)]
    fn external_cancellation_reports_as_open_until_its_notified_fills_arrive(
        #[case] notified: &str,
        #[case] status: OrderStatus,
    ) {
        let instrument = instrument();
        let mut canceled = source(&instrument, OrderSide::Buy);
        canceled.status = VenueStatus::Canceled;
        canceled.remaining_count_fp = FixedPoint(Decimal::ZERO);
        let (emitter, _output) = emitter();
        let fill = report(&canceled, &instrument, emitter.account_id());
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .strategy_id(StrategyId::external())
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from("client-a"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("2.00"))
            .price(Price::from("0.600100"))
            .time_in_force(TimeInForce::Gtc)
            .build();

        let submitted = OrderSubmitted::new(
            order.trader_id(),
            order.strategy_id(),
            instrument.id,
            order.client_order_id(),
            emitter.account_id(),
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(2),
            None,
        );

        order.apply(OrderEventAny::Submitted(submitted)).unwrap();
        let mut state = state(order, &instrument);
        let messages: Value =
            serde_json::from_str(include_str!("../../test_data/websocket_messages.json")).unwrap();
        let mut notice = messages["order_updated_payload"].clone();
        notice["order_id"] = serde_json::json!(canceled.order_id);
        notice["fill_count_fp"] = serde_json::json!(notified);
        state.notice_order(&notice, false, None).unwrap();

        let plan = state
            .plan_order(
                &canceled,
                &[fill],
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();

        let external = plan.external.unwrap();
        assert_eq!(external.order_status, status);
        assert_eq!(external.filled_qty, Quantity::from("0.75"));
    }

    #[rstest]
    fn acknowledgement_after_planning_makes_the_plan_stale() {
        let instrument = instrument();
        let mut source = source(&instrument, OrderSide::Buy);
        source.fill_count_fp = FixedPoint(Decimal::ZERO);
        source.remaining_count_fp = FixedPoint(Decimal::from(2));
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        let (emitter, _output) = emitter();
        let planned = state
            .plan_order(&source, &[], &instrument, &emitter, UnixNanos::from(543))
            .unwrap()
            .unwrap();
        let current_before = state.plan_is_current(&planned);

        state
            .acknowledge(
                ClientOrderId::from("client-a"),
                VenueOrderId::from(source.order_id.as_str()),
                UnixNanos::from(600),
                Decimal::ZERO,
                &emitter,
                None,
            )
            .unwrap();
        let replanned = state
            .plan_order(&source, &[], &instrument, &emitter, UnixNanos::from(544))
            .unwrap()
            .unwrap();

        assert!(current_before);
        assert!(!state.plan_is_current(&planned));
        assert!(state.plan_is_current(&replanned));
    }

    #[rstest]
    #[case(true)]
    #[case(false)]
    fn uncertain_amendment_or_cancellation_is_retained_until_authoritative_terminal_evidence(
        #[case] amendment: bool,
    ) {
        let instrument = instrument();
        let mut source = source(&instrument, OrderSide::Buy);
        source.fill_count_fp = FixedPoint(Decimal::ZERO);
        source.remaining_count_fp = FixedPoint(Decimal::from(2));
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        let (emitter, mut output) = emitter();
        let plan = state
            .plan_order(&source, &[], &instrument, &emitter, UnixNanos::from(543))
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();

        while output.try_recv().is_ok() {}
        let mut order = state.orders[&ClientOrderId::from("client-a")].order.clone();

        let pending = if amendment {
            OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id,
                order.client_order_id(),
                order.account_id(),
                UUID4::new(),
                UnixNanos::from(timestamp(&source.last_update_time).unwrap().as_u64() + 1),
                UnixNanos::from(544),
                false,
                order.venue_order_id(),
                None,
                None,
            ))
        } else {
            OrderEventAny::PendingCancel(OrderPendingCancel::new(
                order.trader_id(),
                order.strategy_id(),
                instrument.id,
                order.client_order_id(),
                order.account_id(),
                UUID4::new(),
                UnixNanos::from(timestamp(&source.last_update_time).unwrap().as_u64() + 1),
                UnixNanos::from(544),
                false,
                order.venue_order_id(),
                None,
            ))
        };

        order.apply(pending).unwrap();
        let status = order.status();
        state.restore(order);
        assert!(
            state
                .plan_order(&source, &[], &instrument, &emitter, UnixNanos::from(545))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            state.orders[&ClientOrderId::from("client-a")]
                .order
                .status(),
            status
        );

        if amendment {
            assert_eq!(
                state.check_amendments(&[]).unwrap_err().to_string(),
                "uncertain amendment lacks authoritative terms"
            );
        } else {
            state.check_amendments(&[]).unwrap();
        }

        assert_eq!(output.len(), 0);
        source.status = VenueStatus::Canceled;
        source.remaining_count_fp = FixedPoint(Decimal::ZERO);
        source.last_update_time = Field::Value("2026-10-16T08:08:08.800000008Z".parse().unwrap());
        let plan = state
            .plan_order(&source, &[], &instrument, &emitter, UnixNanos::from(546))
            .unwrap()
            .unwrap();
        state.check_amendments(std::slice::from_ref(&plan)).unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        assert!(
            matches!(output.try_recv().unwrap(), ExecutionEvent::Order(OrderEventAny::Canceled(event)) if event.client_order_id == ClientOrderId::from("client-a") && event.ts_event == timestamp(&source.last_update_time).unwrap())
        );
        assert_eq!(output.len(), 0);
        assert_eq!(
            state
                .orders
                .get(&ClientOrderId::from("client-a"))
                .unwrap()
                .order
                .status(),
            OrderStatus::Canceled
        );
        assert_eq!(state.positions[&instrument.id], Decimal::ZERO);
    }

    #[rstest]
    fn successfully_routed_position_evidence_prevents_an_older_settlement() {
        let instrument = instrument();
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        state.positions.insert(instrument.id, Decimal::new(75, 2));
        state
            .positions_ts
            .insert(instrument.id, UnixNanos::from(100));
        let (closed, output) = emitter();

        let report = PositionStatusReport::new(
            closed.account_id(),
            instrument.id,
            PositionSide::Long,
            Quantity::from("0.75"),
            UnixNanos::from(200),
            UnixNanos::from(210),
            None,
            None,
            None,
        );

        drop(output);
        assert!(state.apply_position(report.clone(), &closed).is_err());
        assert_eq!(state.positions_ts[&instrument.id], UnixNanos::from(100));
        let (emitter, mut output) = emitter();
        state.apply_position(report.clone(), &emitter).unwrap();

        let ExecutionEvent::Report(ExecutionReport::Position(actual)) = output.try_recv().unwrap()
        else {
            panic!("expected current position report");
        };

        assert_eq!(*actual, report);
        assert_eq!(state.positions_ts[&instrument.id], UnixNanos::from(200));
        assert_eq!(
            state
                .preview(
                    &[],
                    &state.positions,
                    &[Settlement {
                        instrument_id: instrument.id,
                        value: Decimal::ONE,
                        ts_event: UnixNanos::from(150),
                        net: None
                    }],
                    &[],
                )
                .unwrap_err()
                .to_string(),
            "settlement precedes collected execution evidence"
        );
        let barrier = Arc::clone(&state.barrier);
        assert_eq!(
            state
                .settle(
                    &instrument,
                    Decimal::ONE,
                    UnixNanos::from(150),
                    UnixNanos::from(211),
                    &emitter,
                    &mut barrier.lock().unwrap(),
                )
                .unwrap_err()
                .to_string(),
            "settlement precedes collected execution evidence"
        );
        assert_eq!(state.positions[&instrument.id], Decimal::new(75, 2));
        assert_eq!(output.len(), 0);
    }

    #[rstest]
    #[case::identical_flat(true, Decimal::ZERO, Decimal::ONE, 100, true)]
    #[case::first_flat(false, Decimal::ZERO, Decimal::ONE, 100, false)]
    #[case::previously_exposed(true, Decimal::ONE, Decimal::ONE, 100, false)]
    #[case::changed_value(true, Decimal::ZERO, Decimal::ZERO, 100, false)]
    #[case::changed_time(true, Decimal::ZERO, Decimal::ONE, 101, false)]
    fn only_identical_flat_settlement_reauthorizes_after_newer_position_report(
        #[case] prepare_first: bool,
        #[case] opening: Decimal,
        #[case] value: Decimal,
        #[case] timestamp: u64,
        #[case] reauthorized: bool,
    ) {
        use nautilus_common::live::sender::EventSender;
        use nautilus_model::accounts::AccountAny;

        use super::super::settlement::{Registration, publish_close};

        let instrument = instrument();
        let id = instrument.id;
        let (emitter, mut events) = emitter();
        let mut state = PrivateState::new();
        let initial_ts = UnixNanos::from(100);
        let current_ts = UnixNanos::from(200);
        state
            .seed_positions([(id, opening, UnixNanos::from(1))])
            .unwrap();
        let (sender, mut closes) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<_> = sender.into();
        let barrier = Arc::clone(&state.barrier);
        let _registration = Registration::new(sender.clone(), &barrier);

        let close = InstrumentClose::new(
            id,
            Price::from("1.00"),
            InstrumentCloseType::ContractExpired,
            initial_ts,
            initial_ts,
        );

        assert!(!publish_close(&sender, close).unwrap());

        if prepare_first {
            state
                .settle(
                    &instrument,
                    Decimal::ONE,
                    initial_ts,
                    initial_ts,
                    &emitter,
                    &mut barrier.lock().unwrap(),
                )
                .unwrap();

            if !opening.is_zero() {
                assert!(
                    matches!(events.try_recv().unwrap(), ExecutionEvent::Report(ExecutionReport::Position(report)) if report.ts_last == initial_ts)
                );
            }
        }

        assert!(events.is_empty());

        let report = PositionStatusReport::new(
            emitter.account_id(),
            id,
            PositionSide::Flat,
            Quantity::zero(instrument.size_precision),
            current_ts,
            current_ts,
            None,
            None,
            None,
        );

        state.apply_position(report.clone(), &emitter).unwrap();
        assert!(
            matches!(events.try_recv().unwrap(), ExecutionEvent::Report(ExecutionReport::Position(actual)) if *actual == report)
        );
        state.invalidate_coverage();

        let timestamp = UnixNanos::from(timestamp);

        let settlements = [Settlement {
            instrument_id: id,
            value,
            ts_event: timestamp,
            net: None,
        }];

        let projected = state.preview(&[], &state.positions, &settlements, &[]);
        let settled = state.settle(
            &instrument,
            value,
            timestamp,
            current_ts,
            &emitter,
            &mut barrier.lock().unwrap(),
        );

        if reauthorized {
            assert_eq!(projected.unwrap()[&id], Decimal::ZERO);
            settled.unwrap();
            assert!(!publish_close(&sender, close).unwrap());
            let mut cache = Cache::default();
            state
                .ledger
                .refresh(Decimal::new(100_001, 4), HashMap::new())
                .unwrap();
            state.epoch = Some((1, 1));
            state.publish_balance(&emitter, current_ts).unwrap();

            let ExecutionEvent::Account(account) = events.try_recv().unwrap() else {
                panic!("expected the marked account");
            };

            cache.add_account(AccountAny::from(account)).unwrap();
            barrier
                .lock()
                .unwrap()
                .observe(&cache, emitter.account_id());
            assert!(publish_close(&sender, close).unwrap());
            assert!(
                matches!(closes.try_recv().unwrap(), DataEvent::Data(Data::InstrumentClose(actual)) if actual == close)
            );
            assert!(
                state
                    .preview(&[], &state.positions, &settlements, &[])
                    .is_err()
            );
        } else {
            assert_eq!(
                projected.unwrap_err().to_string(),
                "settlement precedes collected execution evidence"
            );
            assert_eq!(
                settled.unwrap_err().to_string(),
                "settlement precedes collected execution evidence"
            );
            assert!(!publish_close(&sender, close).unwrap());
        }

        assert_eq!(state.positions_ts[&id], current_ts);
        assert!(events.is_empty());
        assert!(closes.is_empty());
    }

    #[rstest]
    fn authoritative_reduction_to_already_filled_quantity_closes_without_another_fill() {
        let instrument = instrument();
        let mut source = source(&instrument, OrderSide::Buy);
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        let (emitter, mut output) = emitter();
        let fill = report(&source, &instrument, emitter.account_id());
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&fill),
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();

        while output.try_recv().is_ok() {}
        let id = ClientOrderId::from("client-a");
        let total: Decimal = "99.550024".parse().unwrap();
        state
            .ledger
            .refresh(
                total,
                HashMap::from([(ReservationId::Client(id), Decimal::new(5, 1))]),
            )
            .unwrap();
        source.status = VenueStatus::Executed;
        source.remaining_count_fp = FixedPoint(Decimal::ZERO);
        source.last_update_time = Field::Value("2026-10-16T08:08:08.800000008Z".parse().unwrap());
        let plan = state
            .plan_order(
                &source,
                &[fill],
                &instrument,
                &emitter,
                UnixNanos::from(544),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        assert!(
            matches!(output.try_recv().unwrap(), ExecutionEvent::Order(OrderEventAny::Updated(event)) if event.quantity == Quantity::from("0.75") && event.reconciliation)
        );
        assert_eq!(output.len(), 0);
        assert!(state.orders[&id].order.is_closed());
        assert_eq!(
            state.orders.get(&id).unwrap().order.status(),
            OrderStatus::Filled
        );
        assert_eq!(
            state.orders.get(&id).unwrap().order.filled_qty(),
            Quantity::from("0.75")
        );
        assert_eq!(state.positions[&instrument.id], Decimal::new(75, 2));
        let balance = state.ledger.balance().unwrap();
        assert_eq!(balance.total.as_decimal(), total);
        assert_eq!(balance.locked.as_decimal(), Decimal::ZERO);
        assert_eq!(balance.free.as_decimal(), total);
    }

    #[rstest]
    fn position_notice_counts_new_and_retained_plans_once() {
        let instrument = instrument();
        let owned = submitted(&instrument, OrderSide::Buy, "buy");
        let mut state = state(owned, &instrument);
        let (emitter, _output) = emitter();
        let mut plans = Vec::new();

        for (side, id) in [(OrderSide::Buy, "buy"), (OrderSide::Sell, "sell")] {
            let mut source = source(&instrument, side);
            source.client_order_id = id.into();
            source.order_id = format!("venue-{id}");
            source.status = VenueStatus::Executed;
            source.remaining_count_fp = FixedPoint(Decimal::ZERO);
            let mut fill = report(&source, &instrument, emitter.account_id());
            fill.trade_id = TradeId::from(id);
            fill.commission = Money::from("0 USD");

            if id == "buy" {
                let plan = state
                    .plan_order(
                        &source,
                        std::slice::from_ref(&fill),
                        &instrument,
                        &emitter,
                        UnixNanos::from(543),
                    )
                    .unwrap()
                    .unwrap();
                state.apply_plans(vec![plan], &emitter).unwrap();
            }

            plans.push(
                state
                    .plan_order(
                        &source,
                        &[fill],
                        &instrument,
                        &emitter,
                        UnixNanos::from(543),
                    )
                    .unwrap()
                    .unwrap(),
            );
        }

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut position: MarketPosition =
            serde_json::from_value(fixtures["positions"]["market_positions"][0].clone()).unwrap();
        position.ticker = instrument.id.symbol.to_string();
        position.position_fp = FixedPoint(Decimal::ZERO);
        position.realized_pnl_dollars = FixedPoint(Decimal::ZERO);
        position.fees_paid_dollars = FixedPoint(Decimal::ZERO);
        state.notices_positions.insert(
            instrument.id,
            PositionNotice {
                volume: Decimal::new(150, 2),
                economics: Some(PositionEconomics {
                    position_fp: position.position_fp,
                    realized_pnl_dollars: position.realized_pnl_dollars,
                    fees_paid_dollars: position.fees_paid_dollars,
                }),
                sequence: 0,
            },
        );

        let snapshot = super::super::KalshiExecutionSnapshot {
            orders: Vec::new(),
            fills: Vec::new(),
            positions: vec![position],
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: Some(state.start),
            ts_init: UnixNanos::from(543),
        };

        assert_eq!(
            state
                .check_notices(
                    &snapshot,
                    &plans[..1],
                    &RecoveryNotices::default(),
                    u64::MAX,
                    &[]
                )
                .unwrap_err()
                .to_string(),
            "REST recovery does not yet cover notified traded volume"
        );
        state
            .check_notices(
                &snapshot,
                &plans,
                &RecoveryNotices::default(),
                u64::MAX,
                &[],
            )
            .unwrap();
        assert_eq!(state.orders.len(), 1);
        state
            .notices_positions
            .get_mut(&instrument.id)
            .unwrap()
            .volume = Decimal::new(225, 2);
        assert_eq!(
            state
                .check_notices(
                    &snapshot,
                    &plans,
                    &RecoveryNotices::default(),
                    u64::MAX,
                    &[]
                )
                .unwrap_err()
                .to_string(),
            "REST recovery does not yet cover notified traded volume"
        );
        state
            .notices_positions
            .get_mut(&instrument.id)
            .unwrap()
            .volume = Decimal::new(150, 2);
        state.apply_plans(plans, &emitter).unwrap();
        state
            .check_notices(&snapshot, &[], &RecoveryNotices::default(), u64::MAX, &[])
            .unwrap();
        state
            .notices_positions
            .get_mut(&instrument.id)
            .unwrap()
            .volume = Decimal::new(225, 2);
        assert_eq!(
            state
                .check_notices(&snapshot, &[], &RecoveryNotices::default(), u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            "REST recovery does not yet cover notified traded volume"
        );
    }

    #[rstest]
    fn fill_notice_requires_market_identity() {
        let mut state = PrivateState::new();
        let notice =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["fill_without_market"]
                .clone();
        let notice = serde_json::from_value(notice).unwrap();

        let error = state.notice(&notice, false, None).unwrap_err();

        assert_eq!(
            error.to_string(),
            "private fill notification lacks market identity"
        );
        assert_eq!(state.notices_fills.len(), 1);
        assert!(
            state.notices_fills[&TradeId::from("current-fill")]
                .instrument
                .is_none(),
            "malformed fill must retain identity without an instrument bypass"
        );
        assert_eq!(state.start, UnixNanos::from(1_792_112_523_000_000_000));
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();

        let snapshot = super::super::KalshiExecutionSnapshot {
            orders: Vec::new(),
            fills: Vec::new(),
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: Some(state.start),
            ts_init: UnixNanos::from(u64::MAX - 1000),
        };

        assert_eq!(
            state
                .check_notices(&snapshot, &[], &RecoveryNotices::default(), u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            "REST recovery does not yet cover received fill identities"
        );
    }

    #[rstest]
    fn rest_fill_with_a_different_venue_order_id_keeps_the_notice_pending() {
        let instrument = instrument();
        let mut resting = source(&instrument, OrderSide::Buy);
        resting.fill_count_fp = FixedPoint(Decimal::ZERO);
        resting.remaining_count_fp = FixedPoint(Decimal::from(2));
        resting.yes_price_dollars = FixedPoint(Decimal::new(600_000, 6));
        resting.no_price_dollars = FixedPoint(Decimal::new(400_000, 6));
        let client_id = ClientOrderId::from("client-a");
        let expected_order = VenueOrderId::from(resting.order_id.as_str());
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        let (emitter, mut output) = emitter();
        state
            .acknowledge(
                client_id,
                expected_order,
                timestamp(&resting.created_time).unwrap(),
                Decimal::ZERO,
                &emitter,
                None,
            )
            .unwrap();
        assert!(matches!(
            output.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Accepted(event))
                if event.client_order_id == client_id && event.venue_order_id == expected_order
        ));
        assert!(output.try_recv().is_err());

        let mut message =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["fill_native"]
                .clone();
        let ws_ts_ms = 1_792_112_523_000_u64;
        message["msg"]["trade_id"] = "current-fill".into();
        message["msg"]["fill_id"] = "current-fill".into();
        message["msg"]["order_id"] = serde_json::json!(resting.order_id);
        message["msg"]["market_ticker"] = serde_json::json!(resting.ticker);
        message["msg"]["ts_ms"] = serde_json::json!(ws_ts_ms);
        let message = serde_json::from_value(message).unwrap();
        state.notice(&message, false, None).unwrap();
        let cutoff = state.begin_recovery();
        let trade_id = TradeId::from("current-fill");
        let ws_ts = UnixNanos::from(ws_ts_ms * 1_000_000);

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut candidate: Fill =
            serde_json::from_value(fixtures["fills"]["fills"][0].clone()).unwrap();
        candidate.fill_id = "current-fill".into();
        candidate.trade_id = "current-fill".into();
        candidate.ticker = resting.ticker.clone();
        candidate.market_ticker = resting.ticker.clone();
        candidate.book_side = resting.book_side;
        candidate.outcome_side = resting.outcome_side;
        candidate.yes_price_dollars = resting.yes_price_dollars;
        candidate.no_price_dollars = resting.no_price_dollars;
        candidate.count_fp = FixedPoint(Decimal::new(75, 2));
        candidate.order_id = "order-b".into();
        let rest_ts = timestamp(&candidate.created_time).unwrap();
        assert_ne!(ws_ts, rest_ts);

        let snapshot = super::super::KalshiExecutionSnapshot {
            orders: vec![resting.clone()],
            fills: vec![candidate.clone()],
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: Some(state.start),
            ts_init: UnixNanos::from(543),
        };
        assert_eq!(
            state
                .check_notices(&snapshot, &[], &RecoveryNotices::default(), cutoff, &[])
                .unwrap_err()
                .to_string(),
            "REST recovery does not yet cover received fill identities"
        );
        assert_eq!(snapshot.fills.len(), 1);
        assert_eq!(snapshot.fills[0].order_id, "order-b");
        assert_eq!(state.notices_fills[&trade_id].order, Some(expected_order));
        assert_eq!(state.notices_fills[&trade_id].ts_event, ws_ts);

        let waiting = snapshot
            .fills
            .iter()
            .filter(|fill| fill.order_id == resting.order_id)
            .count();
        assert_eq!(waiting, 0);
        let plan = state
            .plan_order(&resting, &[], &instrument, &emitter, UnixNanos::from(543))
            .unwrap()
            .unwrap();
        assert!(plan.fresh.is_empty());
        assert_eq!(plan.result.filled_qty().as_decimal(), Decimal::ZERO);
        assert_eq!(plan.result.status(), OrderStatus::Accepted);
        state.apply_plans(vec![plan], &emitter).unwrap();
        let mut filled_events = 0;

        while let Ok(event) = output.try_recv() {
            if matches!(event, ExecutionEvent::Order(OrderEventAny::Filled(_))) {
                filled_events += 1;
            }
        }
        assert_eq!(filled_events, 0);
        assert_eq!(
            state.orders[&client_id].order.filled_qty().as_decimal(),
            Decimal::ZERO
        );
        assert_eq!(state.notices_fills[&trade_id].order, Some(expected_order));

        let mut matched = candidate;
        matched.order_id = resting.order_id.clone();
        let mut filled_source = resting;
        filled_source.fill_count_fp = matched.count_fp;
        filled_source.remaining_count_fp = FixedPoint(Decimal::new(125, 2));
        let report = reports::fill(
            &matched,
            &instrument,
            emitter.account_id(),
            &filled_source,
            UnixNanos::from(544),
        )
        .unwrap();
        let plan = state
            .plan_order(
                &filled_source,
                std::slice::from_ref(&report),
                &instrument,
                &emitter,
                UnixNanos::from(544),
            )
            .unwrap()
            .unwrap();
        let snapshot = super::super::KalshiExecutionSnapshot {
            orders: vec![filled_source],
            fills: vec![matched.clone()],
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: Some(state.start),
            ts_init: UnixNanos::from(544),
        };
        state
            .check_notices(
                &snapshot,
                std::slice::from_ref(&plan),
                &RecoveryNotices::default(),
                cutoff,
                &[],
            )
            .unwrap();
        assert_eq!(state.notices_fills[&trade_id].order, Some(expected_order));
        state.apply_plans(vec![plan], &emitter).unwrap();
        state.clear_notices(cutoff, &[]);
        assert!(!state.notices_fills.contains_key(&trade_id));

        let mut events = Vec::new();
        while let Ok(event) = output.try_recv() {
            events.push(event);
        }
        assert_eq!(events.len(), 1);
        let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = &events[0] else {
            panic!("expected one owned OrderFilled");
        };
        assert_eq!(filled.client_order_id, client_id);
        assert_eq!(filled.venue_order_id, expected_order);
        assert_eq!(filled.trade_id, TradeId::from(matched.fill_id.as_str()));
        assert_eq!(filled.ts_event, timestamp(&matched.created_time).unwrap());
        assert_eq!(filled.last_qty.as_decimal(), matched.count_fp.0);
        assert_eq!(filled.last_px.as_decimal(), matched.yes_price_dollars.0);
        assert_eq!(filled.commission.unwrap().as_decimal(), matched.fee_cost.0);
        assert_eq!(
            state.orders[&client_id].order.filled_qty().as_decimal(),
            matched.count_fp.0
        );
    }

    #[rstest]
    fn recovery_delivers_the_corrected_fill_once_for_the_noticed_order() {
        let instrument = instrument();
        let mut resting = source(&instrument, OrderSide::Buy);
        resting.fill_count_fp = FixedPoint(Decimal::ZERO);
        resting.remaining_count_fp = FixedPoint(Decimal::from(2));
        resting.yes_price_dollars = FixedPoint(Decimal::new(600_000, 6));
        resting.no_price_dollars = FixedPoint(Decimal::new(400_000, 6));
        resting.client_order_id = "client-a".into();
        let mut other = resting.clone();
        other.order_id = "order-b".into();
        other.client_order_id = "client-b".into();
        let client_a = ClientOrderId::from("client-a");
        let client_b = ClientOrderId::from("client-b");
        let venue_a = VenueOrderId::from(resting.order_id.as_str());
        let venue_b = VenueOrderId::from(other.order_id.as_str());
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        state.restore(submitted(&instrument, OrderSide::Buy, "client-b"));
        let (emitter, mut output) = emitter();
        let accepted_at = timestamp(&resting.created_time).unwrap();
        state
            .acknowledge(
                client_a,
                venue_a,
                accepted_at,
                Decimal::ZERO,
                &emitter,
                None,
            )
            .unwrap();
        state
            .acknowledge(
                client_b,
                venue_b,
                accepted_at,
                Decimal::ZERO,
                &emitter,
                None,
            )
            .unwrap();
        assert!(matches!(
            output.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Accepted(event))
                if event.client_order_id == client_a && event.venue_order_id == venue_a
        ));
        assert!(matches!(
            output.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Accepted(event))
                if event.client_order_id == client_b && event.venue_order_id == venue_b
        ));
        assert!(output.try_recv().is_err());

        let fill_id = "fill-f";
        let mut message =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["fill_native"]
                .clone();
        let ws_ts_ms = 1_792_112_523_000_u64;
        message["msg"]["trade_id"] = fill_id.into();
        message["msg"]["fill_id"] = fill_id.into();
        message["msg"]["order_id"] = serde_json::json!(resting.order_id);
        message["msg"]["market_ticker"] = serde_json::json!(resting.ticker);
        message["msg"]["ts_ms"] = serde_json::json!(ws_ts_ms);
        let named = serde_json::from_value(message.clone()).unwrap();
        state.notice(&named, false, None).unwrap();
        message["msg"].as_object_mut().unwrap().remove("order_id");
        let replay = serde_json::from_value(message).unwrap();
        state.notice(&replay, false, None).unwrap();
        let cutoff = state.begin_recovery();
        let trade_id = TradeId::from(fill_id);
        let ws_ts = UnixNanos::from(ws_ts_ms * 1_000_000);

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut candidate: Fill =
            serde_json::from_value(fixtures["fills"]["fills"][0].clone()).unwrap();
        candidate.fill_id = fill_id.into();
        candidate.trade_id = fill_id.into();
        candidate.ticker = resting.ticker.clone();
        candidate.market_ticker = resting.ticker.clone();
        candidate.book_side = resting.book_side;
        candidate.outcome_side = resting.outcome_side;
        candidate.yes_price_dollars = resting.yes_price_dollars;
        candidate.no_price_dollars = resting.no_price_dollars;
        candidate.count_fp = FixedPoint(Decimal::new(75, 2));
        candidate.order_id = other.order_id.clone();
        let rest_ts = timestamp(&candidate.created_time).unwrap();
        assert_ne!(ws_ts, rest_ts);

        let mut claimed_by_other = other.clone();
        claimed_by_other.fill_count_fp = candidate.count_fp;
        claimed_by_other.remaining_count_fp = FixedPoint(Decimal::new(125, 2));
        let cutoff_meta = serde_json::from_value(fixtures["cutoff"].clone()).unwrap();
        let mismatched = super::super::KalshiExecutionSnapshot {
            orders: vec![resting.clone(), claimed_by_other],
            fills: vec![candidate.clone()],
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: cutoff_meta,
            lookback_start: Some(state.start),
            ts_init: UnixNanos::from(543),
        };

        let recover = |state: &mut PrivateState,
                       snapshot: &super::super::KalshiExecutionSnapshot|
         -> anyhow::Result<()> {
            let mut plans = Vec::new();

            for source in &snapshot.orders {
                let mut reports = Vec::new();

                for fill in snapshot
                    .fills
                    .iter()
                    .filter(|fill| fill.order_id == source.order_id)
                {
                    let mut report = reports::fill(
                        fill,
                        &instrument,
                        emitter.account_id(),
                        source,
                        snapshot.ts_init,
                    )?;
                    let tracked = state
                        .source_order(source)?
                        .context("tracked order missing")?;
                    report.client_order_id = Some(tracked.client_order_id());
                    reports.push(report);
                }

                if let Some(plan) =
                    state.plan_order(source, &reports, &instrument, &emitter, snapshot.ts_init)?
                {
                    plans.push(plan);
                }
            }

            let coverage =
                state.check_notices(snapshot, &plans, &RecoveryNotices::default(), cutoff, &[]);
            state.apply_plans(plans, &emitter)?;

            if coverage.is_ok() {
                state.clear_notices(cutoff, &[]);
            }

            coverage
        };

        let wrong_report = reports::fill(
            &candidate,
            &instrument,
            emitter.account_id(),
            &mismatched.orders[1],
            mismatched.ts_init,
        )
        .unwrap();
        let admission = state.admit_reports(&Cache::default(), &[], &[wrong_report], None);
        assert_eq!(
            admission.unwrap_err().to_string(),
            "REST fill report conflicts with a pending Kalshi fill notice"
        );
        assert!(!state.reports_admitted);

        let first = recover(&mut state, &mismatched);
        assert!(first.is_err(), "mismatched recovery must stay incomplete");
        assert!(
            output.try_recv().is_err(),
            "mismatched row must not emit a fill"
        );
        assert_eq!(state.notices_fills[&trade_id].order, Some(venue_a));
        assert_eq!(state.notices_fills[&trade_id].ts_event, ws_ts);
        assert_eq!(
            state.orders[&client_a].order.filled_qty().as_decimal(),
            Decimal::ZERO
        );
        assert_eq!(
            state.orders[&client_b].order.filled_qty().as_decimal(),
            Decimal::ZERO
        );

        let mut matched = candidate;
        matched.order_id = resting.order_id.clone();
        let mut filled_source = resting;
        filled_source.fill_count_fp = matched.count_fp;
        filled_source.remaining_count_fp = FixedPoint(Decimal::new(125, 2));
        let corrected = super::super::KalshiExecutionSnapshot {
            orders: vec![filled_source, other],
            fills: vec![matched.clone()],
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: Some(state.start),
            ts_init: UnixNanos::from(544),
        };
        recover(&mut state, &corrected).unwrap();
        assert!(!state.notices_fills.contains_key(&trade_id));
        recover(&mut state, &corrected).unwrap();

        let mut events = Vec::new();

        while let Ok(event) = output.try_recv() {
            events.push(event);
        }

        assert_eq!(events.len(), 1);
        let ExecutionEvent::Order(OrderEventAny::Filled(filled)) = &events[0] else {
            panic!("expected one owned OrderFilled");
        };
        assert_eq!(filled.client_order_id, client_a);
        assert_eq!(filled.venue_order_id, venue_a);
        assert_eq!(filled.trade_id, TradeId::from(matched.fill_id.as_str()));
        assert_eq!(filled.trade_id, trade_id);
        assert_eq!(filled.ts_event, timestamp(&matched.created_time).unwrap());
        assert_eq!(filled.last_qty.as_decimal(), matched.count_fp.0);
        assert_eq!(filled.last_px.as_decimal(), matched.yes_price_dollars.0);
        assert_eq!(filled.commission.unwrap().as_decimal(), matched.fee_cost.0);
        assert_eq!(
            state.orders[&client_a].order.filled_qty().as_decimal(),
            matched.count_fp.0
        );
        assert_eq!(
            state.orders[&client_b].order.filled_qty().as_decimal(),
            Decimal::ZERO
        );
    }

    #[rstest]
    #[case::matching_terms(None, false, VenueStatus::Resting, VenueStatus::Resting, true)]
    #[case::unversioned_amendment(None, true, VenueStatus::Resting, VenueStatus::Resting, false)]
    #[case::same_millisecond_amendment(
        Some(0),
        true,
        VenueStatus::Resting,
        VenueStatus::Resting,
        false
    )]
    #[case::newer_rest_order(Some(1), true, VenueStatus::Resting, VenueStatus::Resting, true)]
    #[case::unknown_matching_terms(None, false, VenueStatus::Unknown, VenueStatus::Resting, true)]
    #[case::unknown_conflicting_terms(
        None,
        true,
        VenueStatus::Unknown,
        VenueStatus::Resting,
        false
    )]
    #[case::unmapped_rest_matches(None, false, VenueStatus::Unknown, VenueStatus::Unknown, true)]
    #[case::unmapped_rest_conflicts(None, true, VenueStatus::Unknown, VenueStatus::Unknown, false)]
    fn concurrent_order_notice_requires_fresh_reservation_terms(
        #[case] notice_age_ms: Option<u64>,
        #[case] amended: bool,
        #[case] notice_status: VenueStatus,
        #[case] rest_status: VenueStatus,
        #[case] covered: bool,
    ) {
        let mut order = source(&instrument(), OrderSide::Buy);
        order.status = rest_status;
        let mut wire = serde_json::to_value(&order).unwrap();
        wire["status"] = serde_json::to_value(notice_status).unwrap();
        if amended {
            wire["remaining_count_fp"] = serde_json::json!("2.00");
            wire["yes_price_dollars"] = serde_json::json!("0.7000");
        }

        let updated = timestamp(&order.last_update_time).unwrap().as_millis();

        if let Some(age) = notice_age_ms {
            wire["last_updated_ts_ms"] = serde_json::json!(updated - age);
        }

        let notice = KalshiWsMessage::UserOrder(KalshiDataMessage {
            id: None,
            sid: 1,
            seq: None,
            sending_ts_ms: None,
            msg: wire,
        });

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();

        let snapshot = super::super::KalshiExecutionSnapshot {
            orders: vec![order],
            fills: Vec::new(),
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: UnixNanos::from(543),
        };

        let mut state = PrivateState::new();
        state.notice(&notice, true, None).unwrap();
        let mut concurrent = RecoveryNotices::default();
        concurrent.record(&notice).unwrap();

        let result = state
            .check_notices(&snapshot, &[], &concurrent, u64::MAX, &[])
            .map_err(|e| e.to_string());

        assert_eq!(
            result,
            if covered {
                Ok(())
            } else {
                Err("REST order does not yet cover notified order terms".to_owned())
            }
        );
    }

    #[rstest]
    #[case::inflight_notice(false, None)]
    #[case::triggering_notice(true, None)]
    #[case::conflicts_resolved_by_cancel(false, Some(VenueStatus::Canceled))]
    #[case::conflicts_resolved_by_fill(false, Some(VenueStatus::Executed))]
    fn order_terms_remain_pending_across_recovery_attempts(
        #[case] triggers_recovery: bool,
        #[case] terminal: Option<VenueStatus>,
    ) {
        let instrument = instrument();
        let mut resting = source(&instrument, OrderSide::Buy);
        resting.status = VenueStatus::Resting;
        resting.yes_price_dollars = FixedPoint(Decimal::new(40, 2));
        let mut unrelated = resting.clone();
        unrelated.order_id = "unrelated-order".into();
        unrelated.client_order_id = "unrelated-client".into();
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();

        let mut snapshot = super::super::KalshiExecutionSnapshot {
            orders: vec![resting.clone(), unrelated.clone()],
            fills: Vec::new(),
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: UnixNanos::from(543),
        };

        let notice = |order: &VenueOrder| {
            KalshiWsMessage::UserOrder(KalshiDataMessage {
                id: None,
                sid: 1,
                seq: None,
                sending_ts_ms: None,
                msg: serde_json::to_value(order).unwrap(),
            })
        };

        let mut state = PrivateState::new();

        let amend = {
            let mut amended = resting;
            amended.yes_price_dollars = FixedPoint(Decimal::new(60, 2));
            amended
        };

        let amended = notice(&amend);
        state.notice(&amended, !triggers_recovery, None).unwrap();

        assert_eq!(
            state
                .check_notices(&snapshot, &[], &RecoveryNotices::default(), u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            "REST order does not yet cover notified order terms",
        );

        state.invalidate_coverage();
        let mut retry = RecoveryNotices::default();
        let unrelated = notice(&unrelated);
        state.notice(&unrelated, true, None).unwrap();
        retry.record(&unrelated).unwrap();

        assert_eq!(
            state
                .check_notices(&snapshot, &[], &retry, u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            "REST order does not yet cover notified order terms",
        );

        snapshot.orders[0] = amend;
        if let Some(terminal) = terminal {
            let mut another = snapshot.orders[0].clone();
            another.yes_price_dollars = FixedPoint(Decimal::new(70, 2));
            let later = notice(&another);
            state.notice(&later, true, None).unwrap();
            retry.record(&later).unwrap();

            assert_eq!(
                state
                    .check_notices(&snapshot, &[], &retry, u64::MAX, &[])
                    .unwrap_err()
                    .to_string(),
                "REST order does not yet cover notified order terms",
            );

            let confirmed = timestamp(&another.last_update_time).unwrap();
            snapshot.orders[0].last_update_time = Field::Value(
                jiff::Timestamp::from_nanosecond(i128::from(confirmed.as_u64()) - 1).unwrap(),
            );
            assert_eq!(
                state
                    .check_notices(&snapshot, &[], &retry, u64::MAX, &[])
                    .unwrap_err()
                    .to_string(),
                "REST order does not yet cover notified update time",
            );

            snapshot.orders[0] = another;
            assert_eq!(
                state
                    .check_notices(&snapshot, &[], &retry, u64::MAX, &[])
                    .unwrap_err()
                    .to_string(),
                "REST order does not yet cover notified order terms",
            );
            snapshot.orders[0].status = terminal;
            snapshot.orders[0].client_order_id = "amended-client-id".into();
            if terminal == VenueStatus::Executed {
                snapshot.orders[0].fill_count_fp = FixedPoint(Decimal::ONE);
            }

            snapshot.orders[0].remaining_count_fp = FixedPoint(Decimal::ZERO);
        }

        state
            .check_notices(&snapshot, &[], &retry, u64::MAX, &[])
            .unwrap();
    }

    #[rstest]
    #[case::covered_fills(false)]
    #[case::missing_fill(true)]
    fn confirmed_order_terms_accept_a_newer_rest_version_across_retries(
        #[case] missing_fill: bool,
    ) {
        let mut order = source(&instrument(), OrderSide::Buy);
        order.status = VenueStatus::Resting;
        let wire = serde_json::to_value(&order).unwrap();
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();

        let mut snapshot = super::super::KalshiExecutionSnapshot {
            orders: vec![order.clone()],
            fills: Vec::new(),
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: UnixNanos::from(543),
        };

        let mut state = PrivateState::new();
        state.notice_order(&wire, false, None).unwrap();
        let notices = RecoveryNotices::default();

        if missing_fill {
            let fill: Fill = serde_json::from_value(fixtures["fills"]["fills"][0].clone()).unwrap();
            state
                .notice_fill(&serde_json::json!({
                    "trade_id": fill.fill_id,
                    "market_ticker": fill.ticker,
                }))
                .unwrap();
            assert_eq!(
                state
                    .check_notices(&snapshot, &[], &notices, u64::MAX, &[])
                    .unwrap_err()
                    .to_string(),
                "REST recovery does not yet cover received fill identities",
            );
            snapshot.fills.push(fill);
        } else {
            state
                .check_notices(&snapshot, &[], &notices, u64::MAX, &[])
                .unwrap();
        }

        state.invalidate_coverage();

        snapshot.orders[0].yes_price_dollars = FixedPoint(Decimal::new(70, 2));
        assert_eq!(
            state
                .check_notices(&snapshot, &[], &notices, u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            "REST order does not yet cover notified order terms",
        );

        let first_version = timestamp(&order.last_update_time).unwrap();
        snapshot.orders[0].last_update_time = Field::Value(
            jiff::Timestamp::from_nanosecond(i128::from(first_version.as_u64()) + 1).unwrap(),
        );
        snapshot.orders[0].client_order_id = "amended-client-id".into();
        state
            .check_notices(&snapshot, &[], &notices, u64::MAX, &[])
            .unwrap();
        state.invalidate_coverage();

        let newer = std::mem::replace(&mut snapshot.orders[0], order);
        assert_eq!(
            state
                .check_notices(&snapshot, &[], &notices, u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            "REST order does not yet cover notified update time",
        );

        state.notice_order(&wire, false, None).unwrap();
        snapshot.orders[0] = newer;
        assert_eq!(
            state
                .check_notices(&snapshot, &[], &notices, u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            "REST order does not yet cover notified order terms",
        );
    }

    #[rstest]
    #[case::new_terms(false, false, false)]
    #[case::repeated_terms(true, false, false)]
    #[case::partial_notice(false, true, false)]
    #[case::partial_notice_same_millisecond(false, true, true)]
    fn stale_rest_does_not_confirm_terms_after_an_uncovered_notice(
        #[case] repeat: bool,
        #[case] partial: bool,
        #[case] same_millisecond: bool,
    ) {
        let mut original = source(&instrument(), OrderSide::Buy);
        original.status = VenueStatus::Resting;
        original.yes_price_dollars = FixedPoint(Decimal::new(40, 2));
        let mut amended = original.clone();
        amended.yes_price_dollars = FixedPoint(Decimal::new(60, 2));

        let mut state = PrivateState::new();
        if repeat {
            state
                .notice_order(&serde_json::to_value(&amended).unwrap(), true, None)
                .unwrap();
        }

        let version = timestamp(&original.last_update_time).unwrap();

        let first = if partial {
            serde_json::json!({
                "order_id": original.order_id,
                "fill_count_fp": "0.00",
                "last_updated_ts_ms": version.as_millis() + u64::from(!same_millisecond),
            })
        } else {
            serde_json::to_value(&original).unwrap()
        };

        state.notice_order(&first, false, None).unwrap();
        let mut wire = serde_json::to_value(&amended).unwrap();
        if same_millisecond {
            wire["last_updated_ts_ms"] = serde_json::json!(version.as_millis());
        }

        state.notice_order(&wire, true, None).unwrap();

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();

        let mut snapshot = super::super::KalshiExecutionSnapshot {
            orders: vec![amended.clone()],
            fills: Vec::new(),
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: UnixNanos::from(543),
        };

        let notices = RecoveryNotices::default();
        assert_eq!(
            state
                .check_notices(&snapshot, &[], &notices, u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            if partial && !same_millisecond {
                "REST order does not yet cover notified update time"
            } else {
                "REST order does not yet cover notified order terms"
            },
        );

        state.invalidate_coverage();

        let next_version = if same_millisecond { 1 } else { 1_000_000 };
        original.last_update_time = Field::Value(
            jiff::Timestamp::from_nanosecond(i128::from(version.as_u64()) + next_version).unwrap(),
        );
        snapshot.orders[0] = original;
        assert_eq!(
            state
                .check_notices(&snapshot, &[], &notices, u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            "REST order does not yet cover notified order terms",
        );

        amended.last_update_time = Field::Value(
            jiff::Timestamp::from_nanosecond(i128::from(version.as_u64()) + 2_000_000).unwrap(),
        );
        snapshot.orders[0] = amended;
        state
            .check_notices(&snapshot, &[], &notices, u64::MAX, &[])
            .unwrap();
    }

    #[rstest]
    #[case::unversioned(false)]
    #[case::after_versioned(true)]
    fn unversioned_partial_notice_prevents_confirmation_across_retries(#[case] versioned: bool) {
        let mut latest = source(&instrument(), OrderSide::Buy);
        latest.status = VenueStatus::Resting;
        latest.yes_price_dollars = FixedPoint(Decimal::new(60, 2));
        let mut state = PrivateState::new();
        let stale_version = timestamp(&latest.last_update_time).unwrap();
        let sparse = serde_json::json!({
            "order_id": latest.order_id,
            "fill_count_fp": latest.fill_count_fp,
        });

        if versioned {
            let mut earlier = sparse.clone();
            earlier["last_updated_ts_ms"] = serde_json::json!(stale_version.as_millis());
            assert!(state.notice_order(&earlier, true, None).is_err());
        }

        assert!(state.notice_order(&sparse, true, None).is_err());
        state
            .notice_order(&serde_json::to_value(&latest).unwrap(), true, None)
            .unwrap();

        // The failed pass can see an exact match from before either amendment
        let covered = state.check_order_notices([&latest], u64::MAX);

        if versioned {
            assert_eq!(
                covered.unwrap_err().to_string(),
                "REST order does not yet cover notified order terms",
            );
        } else {
            covered.unwrap();
        }

        state.invalidate_coverage();

        let stale_version = i128::from(stale_version.as_u64());
        let mut intermediate = latest.clone();
        intermediate.yes_price_dollars = FixedPoint(Decimal::new(40, 2));
        intermediate.last_update_time =
            Field::Value(jiff::Timestamp::from_nanosecond(stale_version + 1_000_000).unwrap());
        assert_eq!(
            state
                .check_order_notices([&intermediate], u64::MAX)
                .unwrap_err()
                .to_string(),
            "REST order does not yet cover notified order terms",
        );

        latest.last_update_time =
            Field::Value(jiff::Timestamp::from_nanosecond(stale_version + 2_000_000).unwrap());
        state.check_order_notices([&latest], u64::MAX).unwrap();
    }

    #[rstest]
    #[case::unversioned(false)]
    #[case::versioned(true)]
    fn older_order_terms_are_confirmed_while_a_newer_fill_is_missing(#[case] versioned: bool) {
        let mut original = source(&instrument(), OrderSide::Buy);
        original.status = VenueStatus::Resting;
        original.yes_price_dollars = FixedPoint(Decimal::new(40, 2));
        original.fill_count_fp = FixedPoint(Decimal::ZERO);
        original.remaining_count_fp = FixedPoint(Decimal::ONE);
        let mut amended = original.clone();
        amended.yes_price_dollars = FixedPoint(Decimal::new(60, 2));
        amended.fill_count_fp = FixedPoint(Decimal::new(50, 2));
        amended.remaining_count_fp = FixedPoint(Decimal::new(50, 2));

        let mut state = PrivateState::new();
        state
            .notice_order(&serde_json::to_value(&original).unwrap(), true, None)
            .unwrap();
        let mut wire = serde_json::to_value(&amended).unwrap();
        if versioned {
            let version = timestamp(&amended.last_update_time).unwrap().as_millis();
            wire["last_updated_ts_ms"] = serde_json::json!(version + 1);
        }

        state.notice_order(&wire, true, None).unwrap();

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();

        let mut snapshot = super::super::KalshiExecutionSnapshot {
            orders: vec![original],
            fills: Vec::new(),
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: None,
            ts_init: UnixNanos::from(543),
        };

        let notices = RecoveryNotices::default();
        assert_eq!(
            state
                .check_notices(&snapshot, &[], &notices, u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            "REST order does not yet cover notified fills",
        );

        state.invalidate_coverage();
        let version = timestamp(&amended.last_update_time).unwrap();
        amended.last_update_time = Field::Value(
            jiff::Timestamp::from_nanosecond(i128::from(version.as_u64()) + 1_000_000).unwrap(),
        );
        snapshot.orders[0] = amended;
        state
            .check_notices(&snapshot, &[], &notices, u64::MAX, &[])
            .unwrap();
    }

    #[rstest]
    #[case::later_partial_fill(VenueStatus::Resting, "0.50", "0.50", "0.6001", true)]
    #[case::terminal_fill(VenueStatus::Executed, "1.00", "0.00", "0.6001", true)]
    #[case::quantity_changed(VenueStatus::Resting, "0.50", "0.75", "0.6001", false)]
    #[case::price_changed(VenueStatus::Resting, "0.50", "0.50", "0.7000", false)]
    #[case::older_fill_count(VenueStatus::Resting, "0.00", "1.00", "0.6001", false)]
    fn later_fill_counts_cover_unchanged_reservation_terms(
        #[case] status: VenueStatus,
        #[case] filled: &str,
        #[case] remaining: &str,
        #[case] price: &str,
        #[case] covered: bool,
    ) {
        let mut order = source(&instrument(), OrderSide::Buy);
        order.status = VenueStatus::Resting;
        order.fill_count_fp = FixedPoint("0.25".parse().unwrap());
        order.remaining_count_fp = FixedPoint("0.75".parse().unwrap());
        order.yes_price_dollars = FixedPoint("0.6001".parse().unwrap());
        let wire = serde_json::to_value(&order).unwrap();
        let notice = RecoveryOrderTerms::deserialize(&wire).unwrap();
        order.status = status;
        order.fill_count_fp = FixedPoint(filled.parse().unwrap());
        order.remaining_count_fp = FixedPoint(remaining.parse().unwrap());
        order.yes_price_dollars = FixedPoint(price.parse().unwrap());

        assert_eq!(notice.covered_by(&order, None).unwrap(), covered);
    }

    #[rstest]
    fn explicit_fill_notice_covers_position_with_older_traded_volume() {
        let instrument = instrument();
        let owned = submitted(&instrument, OrderSide::Buy, "current");
        let mut state = state(owned, &instrument);
        let (emitter, _output) = emitter();
        let mut source = source(&instrument, OrderSide::Buy);
        source.client_order_id = "current".into();
        source.order_id = "venue-current".into();
        source.status = VenueStatus::Executed;
        source.remaining_count_fp = FixedPoint(Decimal::ZERO);
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut fill: Fill = serde_json::from_value(fixtures["fills"]["fills"][0].clone()).unwrap();
        fill.fill_id = "current-fill".into();
        fill.trade_id = "current-fill".into();
        fill.order_id = source.order_id.clone();
        fill.ticker = source.ticker.clone();
        fill.market_ticker = source.ticker.clone();
        fill.book_side = source.book_side;
        fill.outcome_side = source.outcome_side;
        fill.count_fp = source.fill_count_fp;
        fill.yes_price_dollars = source.yes_price_dollars;
        fill.no_price_dollars = source.no_price_dollars;
        fill.fee_cost = FixedPoint(Decimal::ZERO);
        let report = reports::fill(
            &fill,
            &instrument,
            emitter.account_id(),
            &source,
            UnixNanos::from(543),
        )
        .unwrap();
        let plan = state
            .plan_order(
                &source,
                &[report],
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();

        let mut fill_notice =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["fill"]
                .clone();
        fill_notice["msg"]["trade_id"] = serde_json::json!(fill.fill_id);
        fill_notice["msg"]["market_ticker"] = serde_json::json!(fill.ticker);
        let fill_notice = serde_json::from_value(fill_notice).unwrap();
        state.notice(&fill_notice, false, None).unwrap();
        let mut position: MarketPosition =
            serde_json::from_value(fixtures["positions"]["market_positions"][0].clone()).unwrap();
        position.ticker = instrument.id.symbol.to_string();
        position.position_fp = FixedPoint(Decimal::new(75, 2));
        position.realized_pnl_dollars = FixedPoint(Decimal::ZERO);
        position.fees_paid_dollars = FixedPoint(Decimal::ZERO);

        let mut position_notice =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["position_pending"]
                .clone();
        position_notice["msg"]["market_ticker"] = serde_json::json!(position.ticker);
        let position_notice = serde_json::from_value(position_notice).unwrap();
        state.notice(&position_notice, false, None).unwrap();

        let mut snapshot = super::super::KalshiExecutionSnapshot {
            orders: vec![source],
            fills: vec![fill],
            positions: vec![position],
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: Some(state.start),
            ts_init: UnixNanos::from(543),
        };

        let plans = vec![plan];
        let mut concurrent = RecoveryNotices::default();
        concurrent.record(&position_notice).unwrap();
        assert_eq!(
            state
                .check_notices(&snapshot, &plans, &concurrent, u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            "REST recovery does not yet cover notified traded volume"
        );
        state
            .check_notices(
                &snapshot,
                &plans,
                &RecoveryNotices::default(),
                u64::MAX,
                &[],
            )
            .unwrap();

        let mut future =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["fill_future"]
                .clone();
        future["msg"]["market_ticker"] = serde_json::json!(instrument.id.symbol.as_str());
        let future = serde_json::from_value(future).unwrap();
        state.notice(&future, false, None).unwrap();
        state
            .check_notices(
                &snapshot,
                &plans,
                &RecoveryNotices::default(),
                u64::MAX,
                &[],
            )
            .unwrap();
        state.record_execution(&plans);
        assert_eq!(
            state.notices_fills[&TradeId::from("current-fill")].ts_event,
            plans[0].source_ts
        );

        snapshot.positions[0].position_fp = FixedPoint(Decimal::ZERO);
        assert_eq!(
            state
                .check_notices(
                    &snapshot,
                    &plans,
                    &RecoveryNotices::default(),
                    u64::MAX,
                    &[]
                )
                .unwrap_err()
                .to_string(),
            "REST position does not yet cover notified economics"
        );

        snapshot.positions[0].position_fp = FixedPoint(Decimal::new(75, 2));
        let other = InstrumentId::from("OTHER.KALSHI");
        let mut other_position = snapshot.positions[0].clone();
        other_position.ticker = other.symbol.to_string();
        state.notices_positions.insert(
            other,
            PositionNotice {
                volume: Decimal::ONE,
                economics: Some(PositionEconomics {
                    position_fp: other_position.position_fp,
                    realized_pnl_dollars: other_position.realized_pnl_dollars,
                    fees_paid_dollars: other_position.fees_paid_dollars,
                }),
                sequence: 0,
            },
        );

        snapshot.positions.push(other_position);
        assert_eq!(
            state
                .check_notices(
                    &snapshot,
                    &plans,
                    &RecoveryNotices::default(),
                    u64::MAX,
                    &[]
                )
                .unwrap_err()
                .to_string(),
            "REST recovery does not yet cover notified traded volume"
        );

        let mut mismatched =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["fill"]
                .clone();
        mismatched["msg"]["market_ticker"] = serde_json::json!(other.symbol.as_str());
        let mismatched = serde_json::from_value(mismatched).unwrap();
        state.notice(&mismatched, false, None).unwrap();
        assert_eq!(
            state
                .check_notices(
                    &snapshot,
                    &plans,
                    &RecoveryNotices::default(),
                    u64::MAX,
                    &[]
                )
                .unwrap_err()
                .to_string(),
            "REST recovery does not yet cover received fill identities"
        );

        state.notice(&fill_notice, false, None).unwrap();
        state.notices_positions.clear();
        state.clear_notices(u64::MAX, &[]);
        state.notice(&fill_notice, false, None).unwrap();
        let position_updated = snapshot.positions[0].last_updated_ts;
        snapshot.positions[0].last_updated_ts = "2100-01-01T00:00:00Z".parse().unwrap();

        let (position_fp, realized_pnl, fees_paid) = (
            snapshot.positions[0].position_fp,
            snapshot.positions[0].realized_pnl_dollars,
            snapshot.positions[0].fees_paid_dollars,
        );

        let position_economics = || PositionEconomics {
            position_fp,
            realized_pnl_dollars: realized_pnl,
            fees_paid_dollars: fees_paid,
        };

        state.notices_positions.clear();
        state.notices_positions.insert(
            instrument.id,
            PositionNotice {
                volume: Decimal::new(300, 2),
                economics: Some(position_economics()),
                sequence: 0,
            },
        );

        state
            .check_notices(
                &snapshot,
                &plans,
                &RecoveryNotices::default(),
                u64::MAX,
                &[],
            )
            .unwrap();
        state.clear_notices(u64::MAX, &[]);
        state.notice(&fill_notice, false, None).unwrap();
        state.notices_positions.clear();
        state.clear_notices(u64::MAX, &[]);
        assert!(state.has_fill_notice(instrument.id));
        assert_eq!(
            state.covered_fills[&instrument.id],
            UnixNanos::from(1_792_112_523_000_000_000)
        );
        state.notices_positions.insert(
            instrument.id,
            PositionNotice {
                volume: Decimal::new(300, 2),
                economics: Some(position_economics()),
                sequence: 0,
            },
        );

        assert_eq!(
            state
                .check_notices(
                    &snapshot,
                    &plans,
                    &RecoveryNotices::default(),
                    u64::MAX,
                    &[]
                )
                .unwrap_err()
                .to_string(),
            "REST recovery does not yet cover notified traded volume"
        );

        snapshot.positions[0].last_updated_ts = position_updated;
        state
            .check_notices(
                &snapshot,
                &plans,
                &RecoveryNotices::default(),
                u64::MAX,
                &[],
            )
            .unwrap();
        state.clear_notices(u64::MAX, &[]);
        assert!(!state.has_fill_notice(instrument.id));

        state.notices_positions.insert(
            instrument.id,
            PositionNotice {
                volume: Decimal::new(300, 2),
                economics: Some(position_economics()),
                sequence: 0,
            },
        );

        assert_eq!(
            state
                .check_notices(
                    &snapshot,
                    &plans,
                    &RecoveryNotices::default(),
                    u64::MAX,
                    &[]
                )
                .unwrap_err()
                .to_string(),
            "REST recovery does not yet cover notified traded volume"
        );
    }

    #[rstest]
    fn final_close_waits_for_each_offsetting_fill_in_the_canonical_cache() {
        use nautilus_common::{cache::Cache, live::sender::EventSender};
        use nautilus_model::{
            accounts::AccountAny, data::InstrumentClose, enums::InstrumentCloseType,
            events::AccountState,
        };

        use super::super::settlement::{Registration, publish_close};

        let instrument = instrument();
        let buy = submitted(&instrument, OrderSide::Buy, "buy");
        let sell = submitted(&instrument, OrderSide::Sell, "sell");
        let mut cache = Cache::default();
        cache.add_order(buy.clone(), None, None, false).unwrap();
        cache.add_order(sell.clone(), None, None, false).unwrap();
        let mut state = state(buy, &instrument);
        state.restore(sell);
        let (emitter, mut output) = emitter();
        let (sender, mut closes) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<_> = sender.into();
        let _registration = Registration::new(sender.clone(), &state.barrier);

        let mut plans = Vec::new();

        for (side, id, venue) in [
            (OrderSide::Buy, "buy", "venue-buy"),
            (OrderSide::Sell, "sell", "venue-sell"),
        ] {
            let mut source = source(&instrument, side);
            source.client_order_id = id.into();
            source.order_id = venue.into();
            source.status = VenueStatus::Canceled;
            source.remaining_count_fp = FixedPoint(Decimal::ZERO);
            let mut fill = report(&source, &instrument, emitter.account_id());
            fill.trade_id = TradeId::from(id);
            fill.commission = Money::from("0 USD");
            plans.push(
                state
                    .plan_order(
                        &source,
                        &[fill],
                        &instrument,
                        &emitter,
                        UnixNanos::from(543),
                    )
                    .unwrap()
                    .unwrap(),
            );
        }

        let mut notice =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["position_flat"]
                .clone();
        notice["msg"]["market_ticker"] = serde_json::json!(instrument.id.symbol.as_str());
        let notice = serde_json::from_value(notice).unwrap();
        state.notice(&notice, false, None).unwrap();
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut position: MarketPosition =
            serde_json::from_value(fixtures["positions"]["market_positions"][0].clone()).unwrap();
        position.ticker = instrument.id.symbol.to_string();
        position.position_fp = FixedPoint(Decimal::ZERO);
        position.realized_pnl_dollars = FixedPoint(Decimal::ZERO);
        position.fees_paid_dollars = FixedPoint(Decimal::ZERO);

        let snapshot = super::super::KalshiExecutionSnapshot {
            orders: Vec::new(),
            fills: Vec::new(),
            positions: vec![position],
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: Some(state.start),
            ts_init: UnixNanos::from(u64::MAX - 1000),
        };

        assert_eq!(
            state
                .check_notices(&snapshot, &[], &RecoveryNotices::default(), u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            "REST recovery does not yet cover notified traded volume"
        );
        state
            .check_notices(
                &snapshot,
                &plans,
                &RecoveryNotices::default(),
                u64::MAX,
                &[],
            )
            .unwrap();
        state.apply_plans(plans, &emitter).unwrap();
        state
            .check_notices(&snapshot, &[], &RecoveryNotices::default(), u64::MAX, &[])
            .unwrap();
        state.clear_notices(u64::MAX, &[]);
        assert_eq!(state.positions[&instrument.id], Decimal::ZERO);
        assert!(
            state
                .orders
                .values()
                .all(|context| context.order.is_closed())
        );
        let ts_event = UnixNanos::from(u64::MAX - 1000);
        let barrier = Arc::clone(&state.barrier);
        state
            .settle(
                &instrument,
                Decimal::ONE,
                ts_event,
                ts_event,
                &emitter,
                &mut barrier.lock().unwrap(),
            )
            .unwrap();

        let close = InstrumentClose::new(
            instrument.id,
            Price::from("1.000000"),
            InstrumentCloseType::ContractExpired,
            ts_event,
            ts_event,
        );

        let mut account = AccountState::new(
            emitter.account_id(),
            AccountType::Cash,
            Vec::new(),
            Vec::new(),
            true,
            UUID4::new(),
            ts_event,
            ts_event,
            Some(Currency::USD()),
        );

        account.info = Some(nautilus_core::Params::new(
            [(
                "kalshi_session".into(),
                Value::String(state.session.clone()),
            )]
            .into(),
        ));
        cache.add_account(AccountAny::from(account)).unwrap();

        state
            .barrier
            .lock()
            .unwrap()
            .observe(&cache, emitter.account_id());
        assert!(!publish_close(&sender, close).unwrap());

        while let Ok(ExecutionEvent::Order(event)) = output.try_recv() {
            cache.update_order(&event).unwrap();
            state
                .barrier
                .lock()
                .unwrap()
                .observe(&cache, emitter.account_id());

            if event.client_order_id().as_str() == "buy" {
                assert!(!publish_close(&sender, close).unwrap());
            }
        }

        state
            .barrier
            .lock()
            .unwrap()
            .observe(&cache, emitter.account_id());
        assert!(publish_close(&sender, close).unwrap());
        assert!(
            matches!(closes.try_recv().unwrap(), DataEvent::Data(Data::InstrumentClose(actual)) if actual == close)
        );
        assert!(closes.try_recv().is_err());
        assert_eq!(
            cache
                .order_ref(&ClientOrderId::from("buy"))
                .unwrap()
                .trade_ids(),
            vec![&TradeId::from("buy")]
        );
        assert_eq!(
            cache
                .order_ref(&ClientOrderId::from("sell"))
                .unwrap()
                .trade_ids(),
            vec![&TradeId::from("sell")]
        );

        state.invalidate_coverage();
        assert!(!publish_close(&sender, close).unwrap());
        assert!(state.barrier.lock().unwrap().sealed(instrument.id));
        assert!(
            state
                .barrier
                .lock()
                .unwrap()
                .prepare(instrument.id, Decimal::ZERO, ts_event, Decimal::ZERO)
                .is_err()
        );
        assert!(state.barrier.lock().unwrap().is_blocked());
    }

    #[rstest]
    fn settled_context_rejects_unapplied_fill_replays_and_report_admission() {
        use nautilus_common::cache::Cache;
        let instrument = instrument();
        let mut source = source(&instrument, OrderSide::Buy);
        source.status = VenueStatus::Canceled;
        source.remaining_count_fp = FixedPoint(Decimal::ZERO);
        let order = submitted(&instrument, OrderSide::Buy, "client-a");
        let mut state = state(order.clone(), &instrument);
        let (emitter, mut output) = emitter();
        let mut fill = report(&source, &instrument, emitter.account_id());
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&fill),
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        let mut cache = Cache::default();
        cache.add_order(order, None, None, false).unwrap();
        while let Ok(ExecutionEvent::Order(event)) = output.try_recv() {
            cache.update_order(&event).unwrap();
        }

        let timestamp = UnixNanos::from(u64::MAX - 1000);
        let barrier = Arc::clone(&state.barrier);
        state
            .settle(
                &instrument,
                Decimal::ONE,
                timestamp,
                timestamp,
                &emitter,
                &mut barrier.lock().unwrap(),
            )
            .unwrap();
        let prior_trade = fill.trade_id;
        fill.trade_id = TradeId::from("late-unapplied");
        fill.last_qty = Quantity::from("0.25");
        source.fill_count_fp = FixedPoint(Decimal::ONE);
        assert_eq!(
            state
                .plan_order(
                    &source,
                    std::slice::from_ref(&fill),
                    &instrument,
                    &emitter,
                    timestamp
                )
                .err()
                .unwrap()
                .to_string(),
            "unapplied execution evidence after settlement"
        );
        assert!(!state.fill_accounted(ClientOrderId::from("client-a"), fill.trade_id));
        assert!(state.fill_accounted(ClientOrderId::from("client-a"), prior_trade));
        assert_eq!(state.positions[&instrument.id], Decimal::ZERO);
        assert!(state.admit_reports(&cache, &[], &[fill], None).is_err());
        assert!(state.barrier.lock().unwrap().is_blocked());
    }

    #[rstest]
    #[case::absent(false)]
    #[case::restored_order_only(true)]
    fn missing_opening_evidence_is_fatal_even_when_order_restore_seeds_zero(
        #[case] restored_order: bool,
    ) {
        let instrument = instrument();
        let mut state = PrivateState::new();
        if restored_order {
            state.restore(submitted(&instrument, OrderSide::Buy, "client-a"));
        }

        state.seed_positions([]).unwrap();

        let error = state
            .opening(instrument.id, Decimal::ONE, Decimal::ZERO)
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<RecoveryContextError>(),
            Some(RecoveryContextError::Position)
        ));
        assert_eq!(
            state.positions.get(&instrument.id),
            restored_order.then_some(&Decimal::ZERO)
        );
    }

    #[rstest]
    fn retained_opening_mismatch_remains_retryable() {
        let instrument = instrument();
        let mut state = PrivateState::new();
        state
            .seed_positions([(instrument.id, Decimal::ONE, UnixNanos::from(123))])
            .unwrap();

        let error = state
            .opening(instrument.id, Decimal::TWO, Decimal::ZERO)
            .unwrap_err();
        assert!(error.downcast_ref::<RecoveryContextError>().is_none());
        assert_eq!(
            error.to_string(),
            "position cycle lacks cached opening authority"
        );
        assert_eq!(state.positions[&instrument.id], Decimal::ONE);
        assert_eq!(state.positions_ts[&instrument.id], UnixNanos::from(123));
    }

    #[rstest]
    fn restored_unfilled_orders_seed_a_flat_cycle_and_settlement_requires_resolution() {
        let instrument = instrument();
        let mut state = PrivateState::new();
        state.restore(submitted(&instrument, OrderSide::Buy, "client-a"));
        state.seed_positions([]).unwrap();
        assert_eq!(state.positions[&instrument.id], Decimal::ZERO);

        let settlement = Settlement {
            instrument_id: instrument.id,
            value: Decimal::ONE,
            ts_event: UnixNanos::from(u64::MAX - 1000),
            net: None,
        };

        assert_eq!(
            state
                .check_settlements(&[], &[settlement], &[])
                .unwrap_err()
                .to_string(),
            "settlement has unresolved orders"
        );
    }

    #[rstest]
    fn settlement_preflight_projects_a_cross_and_checks_new_external_orders() {
        let (mut submission, mut output, _refresh) =
            cross_submission("settlement-cross", false, false, true);
        admit_cross(&mut submission);
        assert!(matches!(
            output.try_recv().unwrap(),
            ExecutionEvent::Account(_)
        ));
        assert!(matches!(
            output.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Submitted(_))
        ));

        let mut state = submission.state.lock().unwrap();
        let instrument = &submission.definition;
        let emitter = &submission.emitter;
        let client = submission.order.client_order_id();
        let venue = VenueOrderId::from("settlement-cross-venue");
        let ts_settled = UnixNanos::from(u64::MAX - 1_000);
        state.resolve_single_create(&submission.order, false);
        state
            .seed_positions([(instrument.id, Decimal::new(25, 2), UnixNanos::from(1))])
            .unwrap();
        cross_notice(&mut state, cross_wire(&submission.order, venue.as_str()));
        let cutoff = state.begin_recovery();
        let crosses = state.cross_candidates(
            cutoff,
            emitter.account_id(),
            &RecoverySources::default(),
            &empty_cross_snapshot(),
            &[],
        );
        assert_eq!(crosses, [CrossCandidate { client, venue }]);

        let settlements = [Settlement {
            instrument_id: instrument.id,
            value: Decimal::ONE,
            ts_event: ts_settled,
            net: None,
        }];

        state
            .check_settlements(&[], &settlements, &crosses)
            .unwrap();

        let mut row = neutral_recovery_row(instrument);
        row.client_order_id.clear();
        row.order_id = "external-resting-venue".to_owned();
        row.status = VenueStatus::Resting;
        row.remaining_count_fp = FixedPoint(Decimal::new(125, 2));
        let plan = state
            .plan_order(&row, &[], instrument, emitter, ts_settled)
            .unwrap()
            .unwrap();
        assert!(plan.is_open() && plan.mapped);
        assert!(!state.orders.contains_key(&plan.result.client_order_id()));
        assert_eq!(
            state
                .check_settlements(&[plan], &settlements, &crosses)
                .unwrap_err()
                .to_string(),
            "settlement has unresolved orders"
        );

        let barrier = Arc::clone(&state.barrier);
        let mut barrier = barrier.lock().unwrap();
        assert_eq!(
            state
                .settle(
                    instrument,
                    Decimal::ONE,
                    ts_settled,
                    ts_settled,
                    emitter,
                    &mut barrier
                )
                .unwrap_err()
                .to_string(),
            "settlement has unresolved orders"
        );
        assert!(!barrier.sealed(instrument.id));
        let rejection = state
            .stage_rejection(client, submit::POST_ONLY_CROSS_REASON, true, emitter, None)
            .unwrap();
        barrier.receipt(state.route_rejection(client, rejection, emitter).unwrap());
        state.record_cross_rejection(CrossCandidate { client, venue });
        state
            .settle(
                instrument,
                Decimal::ONE,
                ts_settled,
                ts_settled,
                emitter,
                &mut barrier,
            )
            .unwrap();
        assert!(barrier.sealed(instrument.id));
        assert!(!state.has_market_notice(instrument.id));
        assert!(state.ledger.client_reservation(client).is_none());
        assert!(matches!(
            output.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Rejected(_))
        ));
        assert!(matches!(
            output.try_recv().unwrap(),
            ExecutionEvent::Report(ExecutionReport::Position(report)) if report.quantity.is_zero()
        ));
        assert!(output.is_empty());
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn final_report_admission_fences_a_close_and_rejects_a_close_that_won_the_race(
        #[case] cached_close: bool,
        #[values(false, true)] omitted: bool,
    ) {
        use nautilus_common::cache::Cache;
        let instrument = instrument();
        let source = source(&instrument, OrderSide::Buy);
        let order = submitted(&instrument, OrderSide::Buy, "client-a");
        let mut cache = Cache::default();
        cache.add_order(order.clone(), None, None, false).unwrap();
        let mut state = state(order, &instrument);
        let (emitter, _) = emitter();
        let fill = report(&source, &instrument, emitter.account_id());
        state.epoch = Some((1, 2));
        let session = state.session.clone();
        state
            .admit_reports(&cache, &[], std::slice::from_ref(&fill), None)
            .unwrap();
        assert_ne!(state.session, session);
        assert_eq!(state.epoch, None);
        assert!(state.reports_admitted);
        assert!(!state.fill_accounted(ClientOrderId::from("client-a"), fill.trade_id));

        if cached_close {
            cache
                .add_instrument_close(InstrumentClose::new(
                    instrument.id,
                    Price::from("1.000000"),
                    InstrumentCloseType::ContractExpired,
                    UnixNanos::from(u64::MAX - 1000),
                    UnixNanos::from(u64::MAX - 999),
                ))
                .unwrap();
        } else {
            state
                .barrier
                .lock()
                .unwrap()
                .prepare(
                    instrument.id,
                    Decimal::ONE,
                    UnixNanos::from(u64::MAX - 1000),
                    Decimal::ZERO,
                )
                .unwrap();
        }

        let omissions = HashSet::from([fill.venue_order_id]);
        assert_eq!(
            state
                .admit_reports(
                    &cache,
                    &[],
                    std::slice::from_ref(&fill),
                    omitted.then_some((&omissions, fill.ts_event)),
                )
                .unwrap_err()
                .to_string(),
            "unapplied fill report after settlement"
        );
        assert!(!state.fill_accounted(ClientOrderId::from("client-a"), fill.trade_id));
        assert!(state.barrier.lock().unwrap().is_blocked());
    }

    #[rstest]
    fn terminal_ownership_survives_more_than_ten_thousand_unobserved_completions() {
        let instrument = instrument();
        let mut state = PrivateState::new();
        state.positions.insert(instrument.id, Decimal::ZERO);
        state
            .ledger
            .refresh(Decimal::from(100_000), HashMap::new())
            .unwrap();
        let (emitter, _output) = emitter();
        let original = submitted(&instrument, OrderSide::Buy, "client-a");
        let mut first = source(&instrument, OrderSide::Buy);
        first.status = VenueStatus::Executed;
        first.fill_count_fp = FixedPoint(Decimal::from(2));
        first.remaining_count_fp = FixedPoint(Decimal::ZERO);
        for index in 0..10_001 {
            let mut current = first.clone();

            let id = if index == 0 {
                "client-a".to_string()
            } else {
                format!("completed-{index}")
            };

            current.client_order_id = id.clone();

            current.order_id = if index == 0 {
                first.order_id.clone()
            } else {
                format!("venue-{index}")
            };

            state.restore(submitted(&instrument, OrderSide::Buy, &id));
            let mut fill = report(&current, &instrument, emitter.account_id());
            fill.trade_id = TradeId::new(format!("completed-fill-{index}"));
            let plan = state
                .plan_order(
                    &current,
                    &[fill],
                    &instrument,
                    &emitter,
                    UnixNanos::from(543),
                )
                .unwrap()
                .unwrap();
            state.apply_plans(vec![plan], &emitter).unwrap();
        }

        state.restore(original);
        let retained = state.source_order(&first).unwrap().unwrap();
        assert_eq!(retained.client_order_id(), ClientOrderId::from("client-a"));
        assert_eq!(retained.status(), OrderStatus::Filled);
        assert_eq!(retained.filled_qty(), Quantity::from("2.00"));
        assert_eq!(
            retained.trade_ids(),
            vec![&TradeId::from("completed-fill-0")]
        );
        assert_eq!(state.positions[&instrument.id], Decimal::from(20_002));
    }

    #[rstest]
    fn recovery_window_waits_for_canonical_receipts_and_reopens_for_old_notices() {
        use nautilus_common::cache::Cache;

        let instrument = instrument();
        let source = source(&instrument, OrderSide::Buy);
        let original = submitted(&instrument, OrderSide::Buy, "client-a");
        let mut state = state(original.clone(), &instrument);
        let (emitter, mut output) = emitter();
        let fill = report(&source, &instrument, emitter.account_id());
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&fill),
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        let next = UnixNanos::from(u64::MAX - 1000);
        state.advance_recovery(next);
        assert_eq!(state.start, original.ts_init());
        let mut cache = Cache::default();
        cache
            .add_order(original.clone(), None, None, false)
            .unwrap();
        state
            .barrier
            .lock()
            .unwrap()
            .observe(&cache, emitter.account_id());
        state.advance_recovery(next);
        assert_eq!(state.start, original.ts_init());

        while let Ok(event) = output.try_recv() {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected order event");
            };

            cache.update_order(&event).unwrap();
        }

        state
            .barrier
            .lock()
            .unwrap()
            .observe(&cache, emitter.account_id());
        state.advance_recovery(next);
        assert_eq!(
            state.start, next,
            "an observed resting GTC order must not pin broad history"
        );

        if let Some(plan) = state
            .plan_order(
                &source,
                std::slice::from_ref(&fill),
                &instrument,
                &emitter,
                UnixNanos::from(544),
            )
            .unwrap()
        {
            state.apply_plans(vec![plan], &emitter).unwrap();
        }

        assert!(output.try_recv().is_err());
        state.advance_recovery(next);
        assert_eq!(
            state.start, next,
            "a no-op replay must not recreate a receipt"
        );
        let mut notice =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["order_partial_payload"]
                .clone();
        notice["order_id"] = serde_json::json!(source.order_id);
        state.notice_order(&notice, false, None).unwrap();
        assert_eq!(
            state.start,
            original.ts_init(),
            "a replayed notice must reopen order coverage even without another fill"
        );
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();

        let snapshot = super::super::KalshiExecutionSnapshot {
            orders: vec![source],
            fills: Vec::new(),
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: Some(state.start),
            ts_init: next,
        };

        state
            .check_notices(&snapshot, &[], &RecoveryNotices::default(), u64::MAX, &[])
            .unwrap();
    }

    #[rstest]
    #[case::fill(
        "fill_native",
        "REST recovery does not yet cover received fill identities",
        true
    )]
    #[case::order("order_updated_payload", "REST recovery lacks a notified order", true)]
    #[case::position("position_notice", "REST recovery lacks a notified position", false)]
    fn covered_notices_advance_the_window_past_later_notices(
        #[case] late: &str,
        #[case] error: &str,
        #[case] rewinds: bool,
    ) {
        let instrument = instrument();
        let ticker = instrument.id.symbol.as_str();
        let mut state = PrivateState::new();
        let messages: Value =
            serde_json::from_str(include_str!("../../test_data/websocket_messages.json")).unwrap();
        let mut covered = messages["fill_native"]["msg"].clone();
        covered["trade_id"] = "covered-fill".into();
        covered["fill_id"] = "covered-fill".into();
        covered["market_ticker"] = ticker.into();
        covered["ts_ms"] = 1_000.into();
        state.notice_fill(&covered).unwrap();

        let cutoff = state.begin_recovery();
        let mut notice = messages[late].get("msg").unwrap_or(&messages[late]).clone();
        notice["market_ticker"] = ticker.into();
        notice["ticker"] = ticker.into();
        notice["trade_id"] = "late-fill".into();
        notice["fill_id"] = "late-fill".into();
        notice["ts_ms"] = 2_000.into();
        notice["created_ts_ms"] = 2_000.into();
        match late {
            "fill_native" => state.notice_fill(&notice).unwrap(),
            "order_updated_payload" => state.notice_order(&notice, false, None).unwrap(),
            _ => state.notice_position(&notice).unwrap(),
        }

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut fill: Fill = serde_json::from_value(fixtures["fills"]["fills"][0].clone()).unwrap();
        fill.fill_id = "covered-fill".into();
        fill.ticker = ticker.into();
        let covered_at = timestamp(&fill.created_time).unwrap();
        let next = UnixNanos::from(u64::MAX - 1000);

        let snapshot = super::super::KalshiExecutionSnapshot {
            orders: Vec::new(),
            fills: vec![fill],
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: Some(state.start),
            ts_init: next,
        };

        let concurrent = RecoveryNotices::default();
        let incomplete = state
            .check_notices(&snapshot, &[], &concurrent, u64::MAX, &[])
            .unwrap_err()
            .to_string();
        let covered = state.check_notices(&snapshot, &[], &concurrent, cutoff, &[]);
        state.clear_notices(cutoff, &[]);
        state.advance_recovery(next);

        assert_eq!(incomplete, error);
        covered.unwrap();
        assert_eq!(
            state.start,
            if rewinds {
                UnixNanos::from(2_000_000_000)
            } else {
                next
            }
        );
        assert!(
            !state
                .notices_fills
                .contains_key(&TradeId::from("covered-fill"))
        );
        assert_eq!(state.covered_fills.get(&instrument.id), Some(&covered_at));
        assert!(state.has_market_notice(instrument.id));
        assert!(!state.has_market_notice(parse_instrument_id("OTHER-MARKET").unwrap()));
    }

    #[rstest]
    #[case(0, "REST recovery lacks a notified order")]
    #[case(1, "REST order does not yet cover notified fills")]
    #[case(2, "REST order does not yet cover notified update time")]
    #[case(3, "")]
    fn received_order_evidence_waits_for_rest_identity_quantity_and_time(
        #[case] evidence: u8,
        #[case] error: &str,
    ) {
        let instrument = instrument();
        let mut source = source(&instrument, OrderSide::Buy);
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        let updated = timestamp(&source.last_update_time).unwrap();
        let mut notice =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["order_updated_payload"]
                .clone();
        notice["order_id"] = serde_json::json!(source.order_id);
        notice["last_updated_ts_ms"] = serde_json::json!(updated.as_u64() / 1_000_000 + 1);
        state.notice_order(&notice, false, None).unwrap();

        if evidence == 1 {
            source.fill_count_fp = FixedPoint(Decimal::ZERO);
        }

        if evidence == 3 {
            let time =
                jiff::Timestamp::from_nanosecond(i128::from(updated.as_u64()) + 1_000_000).unwrap();
            source.last_update_time = Field::Value(time);
        }

        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();

        let snapshot = super::super::KalshiExecutionSnapshot {
            orders: if evidence == 0 {
                Vec::new()
            } else {
                vec![source]
            },
            fills: Vec::new(),
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: Some(state.start),
            ts_init: updated,
        };

        let result =
            state.check_notices(&snapshot, &[], &RecoveryNotices::default(), u64::MAX, &[]);

        if error.is_empty() {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().to_string(), error);
        }
    }

    #[rstest]
    #[case::external(true)]
    #[case::same_text_client(false)]
    fn held_external_order_notices_preserve_the_fill_window(#[case] external: bool) {
        let mut state = PrivateState::new();
        state.start = UnixNanos::from(20_000_000_000);
        let id = VenueOrderId::from("old-order");
        let reservation = if external {
            ReservationId::Venue(id)
        } else {
            ReservationId::Client(ClientOrderId::from(id.as_str()))
        };

        state
            .ledger
            .refresh(
                Decimal::ONE,
                HashMap::from([(reservation, Decimal::new(1, 1))]),
            )
            .unwrap();
        let mut notice =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["order_created_payload"]
                .clone();
        notice["order_id"] = serde_json::json!(id.as_str());
        state.notice_order(&notice, false, None).unwrap();
        assert_eq!(
            state.start,
            UnixNanos::from(if external {
                20_000_000_000
            } else {
                1_000_000_000
            })
        );
        assert_eq!(
            state.external_order_notices(),
            if external { vec![id] } else { Vec::new() }
        );
    }

    #[rstest]
    #[case(false, true)]
    #[case(true, true)]
    #[case(true, false)]
    fn admitted_historical_reports_reopen_coverage_until_canonical_consumption(
        #[case] include_order: bool,
        #[case] include_fill: bool,
    ) {
        use nautilus_common::cache::Cache;

        let instrument = instrument();
        let source = source(&instrument, OrderSide::Buy);
        let (emitter, mut output) = emitter();
        let mut original = submitted(&instrument, OrderSide::Buy, "client-a");
        let accepted = timestamp(&source.created_time).unwrap();

        let event = OrderAccepted::new(
            original.trader_id(),
            original.strategy_id(),
            instrument.id,
            original.client_order_id(),
            source.order_id.as_str().into(),
            emitter.account_id(),
            UUID4::new(),
            accepted,
            accepted,
            false,
            None,
        );

        original.apply(OrderEventAny::Accepted(event)).unwrap();
        let mut cache = Cache::default();
        cache
            .add_order(original.clone(), None, None, false)
            .unwrap();
        let mut state = state(original.clone(), &instrument);
        let next = UnixNanos::from(u64::MAX - 1000);
        state.start = next;
        let fill = report(&source, &instrument, emitter.account_id());

        let orders = if include_order {
            vec![
                reports::order(
                    &source,
                    &instrument,
                    emitter.account_id(),
                    Some(&original),
                    next,
                )
                .unwrap()
                .unwrap(),
            ]
        } else {
            Vec::new()
        };

        state
            .admit_reports(
                &cache,
                &orders,
                if include_fill {
                    std::slice::from_ref(&fill)
                } else {
                    &[]
                },
                None,
            )
            .unwrap();

        assert_eq!(state.start, accepted.min(fill.ts_event));
        assert!(!state.fill_accounted(original.client_order_id(), fill.trade_id));
        assert_eq!(state.positions[&instrument.id], Decimal::ZERO);
        state.advance_recovery(next);
        assert_eq!(state.start, accepted.min(fill.ts_event));
        state
            .barrier
            .lock()
            .unwrap()
            .observe(&cache, emitter.account_id());
        state.advance_recovery(next);
        assert_eq!(state.start, accepted.min(fill.ts_event));
        let plan = state
            .plan_order(
                &source,
                std::slice::from_ref(&fill),
                &instrument,
                &emitter,
                next,
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();

        while let Ok(event) = output.try_recv() {
            let ExecutionEvent::Order(event) = event else {
                panic!("expected order event");
            };

            cache.update_order(&event).unwrap();
        }

        state
            .barrier
            .lock()
            .unwrap()
            .observe(&cache, emitter.account_id());
        state.advance_recovery(next);
        assert_eq!(state.start, next);
        assert_eq!(state.positions[&instrument.id], Decimal::new(75, 2));
        assert!(state.fill_accounted(original.client_order_id(), fill.trade_id));
    }

    #[rstest]
    #[case("missing", false)]
    #[case("net", false)]
    #[case("pnl", false)]
    #[case("fees", false)]
    #[case("covered", false)]
    #[case("covered", true)]
    fn position_notifications_require_matching_rest_economics(
        #[case] evidence: &str,
        #[case] settled: bool,
    ) {
        let instrument = instrument();
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut position: MarketPosition =
            serde_json::from_value(fixtures["positions"]["market_positions"][0].clone()).unwrap();
        position.ticker = instrument.id.symbol.to_string();
        position.position_fp = FixedPoint(Decimal::new(75, 2));
        position.realized_pnl_dollars = FixedPoint(Decimal::new(-37, 4));
        position.fees_paid_dollars = FixedPoint(Decimal::new(23, 4));

        let mut notice =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["position_economics"]
                .clone();
        notice["msg"]["market_ticker"] = serde_json::json!(position.ticker);
        let notice = serde_json::from_value(notice).unwrap();
        state.advance_recovery(UnixNanos::from(u64::MAX - 1000));
        state.notice(&notice, false, None).unwrap();
        state.invalidate_coverage();
        assert_eq!(state.start, UnixNanos::from(0));

        match evidence {
            "net" => position.position_fp = FixedPoint(Decimal::ZERO),
            "pnl" => position.realized_pnl_dollars = FixedPoint(Decimal::ZERO),
            "fees" => position.fees_paid_dollars = FixedPoint(Decimal::ZERO),
            _ => {}
        }

        let positions = if evidence == "missing" {
            Vec::new()
        } else {
            vec![position]
        };

        let snapshot = super::super::KalshiExecutionSnapshot {
            orders: Vec::new(),
            fills: Vec::new(),
            positions: if settled {
                Vec::new()
            } else {
                positions.clone()
            },
            positions_settled: if settled { positions } else { Vec::new() },
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: Some(state.start),
            ts_init: UnixNanos::from(u64::MAX - 1000),
        };

        let result =
            state.check_notices(&snapshot, &[], &RecoveryNotices::default(), u64::MAX, &[]);

        if evidence == "covered" {
            result.unwrap();
        } else {
            assert!(
                result.is_err(),
                "stale {evidence} evidence covered a position notification"
            );
        }

        state.clear_notices(u64::MAX, &[]);
        state
            .check_notices(&snapshot, &[], &RecoveryNotices::default(), u64::MAX, &[])
            .unwrap();
    }

    #[rstest]
    fn position_only_notice_keeps_a_flat_final_close_withheld() {
        use nautilus_common::{cache::Cache, live::sender::EventSender};
        use nautilus_model::{
            accounts::AccountAny, data::InstrumentClose, enums::InstrumentCloseType,
            events::AccountState,
        };

        use super::super::settlement::{Registration, publish_close};
        let instrument = instrument();
        let original = submitted(&instrument, OrderSide::Buy, "client-a");
        let mut state = state(original.clone(), &instrument);
        let (emitter, mut output) = emitter();
        let mut source = source(&instrument, OrderSide::Buy);
        source.status = VenueStatus::Canceled;
        source.fill_count_fp = FixedPoint(Decimal::ZERO);
        source.remaining_count_fp = FixedPoint(Decimal::ZERO);
        let plan = state
            .plan_order(&source, &[], &instrument, &emitter, UnixNanos::from(543))
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        let mut cache = Cache::default();
        cache.add_order(original, None, None, false).unwrap();
        while let Ok(ExecutionEvent::Order(event)) = output.try_recv() {
            cache.update_order(&event).unwrap();
        }

        assert!(
            state.orders[&ClientOrderId::from("client-a")]
                .order
                .is_closed()
        );
        state
            .barrier
            .lock()
            .unwrap()
            .observe(&cache, emitter.account_id());
        let (sender, mut closes) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<_> = sender.into();
        let _registration = Registration::new(sender.clone(), &state.barrier);
        let next = UnixNanos::from(u64::MAX - 1000);
        state.advance_recovery(next);
        assert_eq!(state.start, next);

        let mut notice =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["position_economics"]
                .clone();
        notice["msg"]["market_ticker"] = serde_json::json!(instrument.id.symbol.as_str());
        let notice = serde_json::from_value(notice).unwrap();
        state.notice(&notice, false, None).unwrap();
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();

        let snapshot = super::super::KalshiExecutionSnapshot {
            orders: vec![source],
            fills: Vec::new(),
            positions: Vec::new(),
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: Some(state.start),
            ts_init: next,
        };

        assert_eq!(
            state
                .check_notices(&snapshot, &[], &RecoveryNotices::default(), u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            "REST recovery lacks a notified position"
        );
        assert_eq!(state.start, next);

        let close = InstrumentClose::new(
            instrument.id,
            Price::from("1.000000"),
            InstrumentCloseType::ContractExpired,
            next,
            next,
        );

        let account = AccountState::new(
            emitter.account_id(),
            AccountType::Cash,
            Vec::new(),
            Vec::new(),
            true,
            UUID4::new(),
            next,
            next,
            Some(Currency::USD()),
        );

        cache.add_account(AccountAny::from(account)).unwrap();
        state
            .barrier
            .lock()
            .unwrap()
            .observe(&cache, emitter.account_id());
        assert!(!publish_close(&sender, close).unwrap());
        assert!(closes.try_recv().is_err());
    }

    #[rstest]
    fn malformed_position_economics_remain_pending_until_valid_replay() {
        let instrument = instrument();
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut position: MarketPosition =
            serde_json::from_value(fixtures["positions"]["market_positions"][0].clone()).unwrap();
        position.ticker = instrument.id.symbol.to_string();
        position.position_fp = FixedPoint(Decimal::ZERO);
        position.realized_pnl_dollars = FixedPoint(Decimal::new(-42000, 6));
        position.fees_paid_dollars = FixedPoint(Decimal::new(1700, 6));

        let mut message =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["position_malformed_fees"]
                .clone();
        message["msg"]["market_ticker"] = serde_json::json!(position.ticker);
        message["msg"]["position_fp"] = serde_json::json!(position.position_fp);
        message["msg"]["realized_pnl_dollars"] = serde_json::json!(FixedPoint(
            position.realized_pnl_dollars.0 - position.fees_paid_dollars.0
        ));

        assert!(
            state
                .notice(
                    &serde_json::from_value(message.clone()).unwrap(),
                    false,
                    None
                )
                .is_err()
        );
        state.invalidate_coverage();

        let mut snapshot = super::super::KalshiExecutionSnapshot {
            orders: Vec::new(),
            fills: Vec::new(),
            positions: vec![position.clone()],
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: Some(state.start),
            ts_init: UnixNanos::from(u64::MAX - 1000),
        };

        assert_eq!(
            state
                .check_notices(&snapshot, &[], &RecoveryNotices::default(), u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            "private position notification remains malformed"
        );
        assert_eq!(state.recovery_targets(), vec![instrument.id]);
        message["msg"]["fees_paid_dollars"] =
            serde_json::to_value(position.fees_paid_dollars).unwrap();
        state
            .notice(
                &serde_json::from_value(message.clone()).unwrap(),
                false,
                None,
            )
            .unwrap();
        state
            .check_notices(&snapshot, &[], &RecoveryNotices::default(), u64::MAX, &[])
            .unwrap();
        message["msg"]["position_fp"] = "-0.37".into();
        state
            .notice(&serde_json::from_value(message).unwrap(), false, None)
            .unwrap();
        assert_eq!(
            state
                .check_notices(&snapshot, &[], &RecoveryNotices::default(), u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            "REST position does not yet cover notified economics"
        );
        snapshot.positions[0].position_fp = FixedPoint(Decimal::new(-37, 2));
        state
            .check_notices(&snapshot, &[], &RecoveryNotices::default(), u64::MAX, &[])
            .unwrap();
        state.clear_notices(u64::MAX, &[]);
        assert!(state.recovery_targets().is_empty());
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn position_volume_requirement_survives_older_and_malformed_notices(#[case] malformed: bool) {
        let instrument = instrument();
        let mut state = state(
            submitted(&instrument, OrderSide::Buy, "client-a"),
            &instrument,
        );
        let (emitter, _output) = emitter();
        let mut source = source(&instrument, OrderSide::Buy);
        source.fill_count_fp = FixedPoint(Decimal::new(150, 2));
        source.remaining_count_fp = FixedPoint(Decimal::new(50, 2));
        let mut fill = report(&source, &instrument, emitter.account_id());
        fill.commission = Money::from("0 USD");
        let plan = state
            .plan_order(
                &source,
                &[fill],
                &instrument,
                &emitter,
                UnixNanos::from(543),
            )
            .unwrap()
            .unwrap();
        state.apply_plans(vec![plan], &emitter).unwrap();
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut position: MarketPosition =
            serde_json::from_value(fixtures["positions"]["market_positions"][0].clone()).unwrap();
        position.ticker = instrument.id.symbol.to_string();
        position.position_fp = FixedPoint(Decimal::new(150, 2));
        position.realized_pnl_dollars = FixedPoint(Decimal::ZERO);
        position.fees_paid_dollars = FixedPoint(Decimal::ZERO);

        let mut message =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["position_volume"]
                .clone();
        message["msg"]["market_ticker"] = serde_json::json!(position.ticker);
        message["msg"]["fees_paid_dollars"] =
            serde_json::json!(if malformed { "malformed" } else { "0.000000" });

        let result = state.notice(
            &serde_json::from_value(message.clone()).unwrap(),
            false,
            None,
        );
        assert_eq!(result.is_err(), malformed);
        state.invalidate_coverage();
        message["msg"]["volume_fp"] = "1.50".into();
        message["msg"]["fees_paid_dollars"] = "0.000000".into();
        state
            .notice(&serde_json::from_value(message).unwrap(), false, None)
            .unwrap();

        let snapshot = super::super::KalshiExecutionSnapshot {
            orders: Vec::new(),
            fills: Vec::new(),
            positions: vec![position],
            positions_settled: Vec::new(),
            cutoff: serde_json::from_value(fixtures["cutoff"].clone()).unwrap(),
            lookback_start: Some(state.start),
            ts_init: UnixNanos::from(u64::MAX - 1000),
        };

        assert_eq!(
            state
                .check_notices(&snapshot, &[], &RecoveryNotices::default(), u64::MAX, &[])
                .unwrap_err()
                .to_string(),
            "REST recovery does not yet cover notified traded volume"
        );
    }

    #[rstest]
    #[case("2.50", OrderSide::Sell, "1.25", "0", true)]
    #[case("-2.50", OrderSide::Buy, "1.25", "0", true)]
    #[case("2.50", OrderSide::Buy, "1.25", "0", false)]
    #[case("-2.50", OrderSide::Sell, "1.25", "0", false)]
    #[case("0", OrderSide::Sell, "1.25", "0", false)]
    #[case("2.50", OrderSide::Sell, "2.51", "0", false)]
    #[case("2.50", OrderSide::Sell, "1.25", "1.25", false)]
    #[case("2.50", OrderSide::Sell, "1.26", "1.25", false)]
    fn reduction_uses_account_net_and_external_remaining_quantity(
        #[case] net: &str,
        #[case] side: OrderSide,
        #[case] qty: &str,
        #[case] external: &str,
        #[case] admitted: bool,
    ) {
        let instrument = instrument();
        let mut state = PrivateState::new();
        state.positions.insert(instrument.id, net.parse().unwrap());
        state
            .external_leaves
            .insert((instrument.id, side), external.parse().unwrap());
        let other = InstrumentId::from("OTHER.KALSHI");
        state
            .external_leaves
            .insert((other, side), Decimal::from(100));
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .strategy_id("REDUCE-002".into())
            .side(side)
            .quantity(Quantity::from(qty))
            .price(Price::from("0.600000"))
            .time_in_force(TimeInForce::Ioc)
            .reduce_only(true)
            .build();
        assert_eq!(
            state
                .check_reduction(&order, Some(net.parse().unwrap()))
                .is_ok(),
            admitted
        );
    }

    #[rstest]
    #[case(OrderSide::Sell, "2.50")]
    #[case(OrderSide::Buy, "-2.50")]
    fn concurrent_reductions_retain_quantity_until_definitive_rejection(
        #[case] side: OrderSide,
        #[case] net: &str,
        #[values(false, true)] same_strategy: bool,
    ) {
        let instrument = instrument();
        let position_qty: Decimal = net.parse().unwrap();
        let mut state = PrivateState::new();
        state.positions.insert(instrument.id, net.parse().unwrap());
        state
            .ledger
            .refresh(Decimal::from(10), HashMap::new())
            .unwrap();
        let state = Arc::new(Mutex::new(state));
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let (emitter, mut output) = emitter();

        #[allow(
            clippy::needless_collect,
            reason = "both workers must start before the admission barrier"
        )]
        let threads: Vec<_> = (0..2)
            .map(|i| {
                let state = Arc::clone(&state);
                let barrier = Arc::clone(&barrier);
                let emitter = emitter.clone();

                let mut order = OrderTestBuilder::new(OrderType::Limit)
                    .instrument_id(instrument.id)
                    .strategy_id(if same_strategy {
                        "REDUCE-001".into()
                    } else {
                        format!("REDUCE-00{i}").into()
                    })
                    .client_order_id(format!("reduction-{i}").into())
                    .quantity(Quantity::from("1.50"))
                    .price(Price::from("0.600000"))
                    .side(side)
                    .time_in_force(TimeInForce::Ioc)
                    .reduce_only(true)
                    .build();

                std::thread::spawn(move || {
                    barrier.wait();
                    let result = state.lock().unwrap().submit(
                        &mut order,
                        Decimal::ONE,
                        Some(position_qty),
                        &emitter,
                        None,
                    );
                    (order, result.is_ok())
                })
            })
            .collect();

        barrier.wait();
        let outcomes: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        let mut state = state.lock().unwrap();
        let successful = outcomes
            .iter()
            .find(|(_, success)| *success)
            .unwrap()
            .0
            .clone();
        let mut denied = outcomes
            .iter()
            .find(|(_, success)| !*success)
            .unwrap()
            .0
            .clone();
        assert_eq!(outcomes.iter().filter(|(_, success)| *success).count(), 1);
        assert_eq!(state.orders.len(), 1);
        assert_eq!(
            state.ledger.balance().unwrap().locked.as_decimal(),
            Decimal::ONE
        );
        assert_eq!(denied.status(), OrderStatus::Initialized);
        assert!(state.check_reduction(&denied, Some(position_qty)).is_err());
        state
            .reject_submission(
                successful.client_order_id(),
                "definitive venue rejection",
                false,
                &emitter,
                None,
            )
            .unwrap();
        state
            .submit(
                &mut denied,
                Decimal::ONE,
                Some(position_qty),
                &emitter,
                None,
            )
            .unwrap();
        assert_eq!(
            state.ledger.balance().unwrap().locked.as_decimal(),
            Decimal::ONE
        );
        assert_eq!(
            state.positions[&instrument.id],
            net.parse::<Decimal>().unwrap()
        );
        let mut events = Vec::new();

        while let Ok(event) = output.try_recv() {
            if let ExecutionEvent::Order(event) = event {
                events.push(event);
            }
        }

        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Submitted(_)))
                .count(),
            2
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, OrderEventAny::Rejected(_)))
                .count(),
            1
        );
    }

    #[rstest]
    fn unknown_cash_does_not_block_submission_or_rejection() {
        let instrument = instrument();
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .client_order_id("client-a".into())
            .quantity(Quantity::from("2.00"))
            .price(Price::from("0.600100"))
            .build();
        let mut state = PrivateState::new();
        let (emitter, mut output) = emitter();

        state
            .submit(&mut order, Decimal::ONE, None, &emitter, None)
            .unwrap();
        state
            .reject_submission(order.client_order_id(), "rejected", false, &emitter, None)
            .unwrap();

        assert!(matches!(
            output.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Submitted(_))
        ));
        assert!(matches!(
            output.try_recv().unwrap(),
            ExecutionEvent::Order(OrderEventAny::Rejected(_))
        ));
        assert!(output.try_recv().is_err());
        assert_eq!(
            state.orders[&order.client_order_id()].order.status(),
            OrderStatus::Rejected
        );
    }

    #[rstest]
    #[case::recovered(true)]
    #[case::pending(false)]
    fn admission_marks_account_state_only_for_a_recovered_session(#[case] recovered: bool) {
        let instrument = instrument();
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .client_order_id("client-a".into())
            .quantity(Quantity::from("2.00"))
            .price(Price::from("0.600100"))
            .build();
        let mut state = PrivateState::new();
        state
            .ledger
            .refresh(Decimal::from(10), HashMap::new())
            .unwrap();
        state.epoch = recovered.then_some((1, 2));
        let (emitter, mut output) = emitter();

        state
            .submit(&mut order, Decimal::ONE, None, &emitter, None)
            .unwrap();

        let ExecutionEvent::Account(account) = output.try_recv().unwrap() else {
            panic!("expected account state");
        };

        assert_eq!(
            account.info.map(|info| info["kalshi_session"].clone()),
            recovered.then(|| Value::String(state.session.clone()))
        );
        assert_eq!(account.balances[0].locked.as_decimal(), Decimal::ONE);
    }

    #[rstest]
    fn immediate_terminal_evidence_precedes_local_submission_and_ack(
        #[values(false, true)] ack_first: bool,
        #[values(TimeInForce::Ioc, TimeInForce::Fok)] tif: TimeInForce,
    ) {
        let instrument = instrument();
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .client_order_id("client-a".into())
            .quantity(Quantity::from("2.00"))
            .price(Price::from("0.600100"))
            .time_in_force(tif)
            .build();
        let mut state = PrivateState::new();
        state
            .ledger
            .refresh(Decimal::from(10), HashMap::new())
            .unwrap();
        let (emitter, mut output) = emitter();
        state
            .submit(&mut order, Decimal::ONE, None, &emitter, None)
            .unwrap();
        let mut source = source(&instrument, OrderSide::Buy);
        source.status = VenueStatus::Canceled;
        source.fill_count_fp = FixedPoint(Decimal::ZERO);
        source.remaining_count_fp = FixedPoint(Decimal::ZERO);
        let before_submit =
            jiff::Timestamp::from_nanosecond(i128::from(order.ts_last().as_u64() - 2_000_000_000))
                .unwrap();
        source.created_time = Field::Value(before_submit);
        source.last_update_time = Field::Value(before_submit);
        let venue_id = VenueOrderId::from(source.order_id.as_str());

        if ack_first {
            state
                .acknowledge(
                    order.client_order_id(),
                    venue_id,
                    UnixNanos::from(order.ts_last().as_u64() + 1_000_000_000),
                    Decimal::ZERO,
                    &emitter,
                    None,
                )
                .unwrap();
        }

        let plan = state
            .plan_order(&source, &[], &instrument, &emitter, order.ts_last())
            .unwrap();
        assert!(
            plan.is_some(),
            "terminal venue evidence was discarded as stale"
        );
        state.apply_plans(vec![plan.unwrap()], &emitter).unwrap();
        state
            .acknowledge(
                order.client_order_id(),
                venue_id,
                order.ts_last(),
                Decimal::ZERO,
                &emitter,
                None,
            )
            .unwrap();
        assert_eq!(
            state.orders[&order.client_order_id()].order.status(),
            OrderStatus::Canceled
        );
        assert_eq!(
            state.ledger.balance().unwrap().locked.as_decimal(),
            Decimal::ZERO
        );
        let mut events = Vec::new();

        while let Ok(event) = output.try_recv() {
            if let ExecutionEvent::Order(event) = event {
                events.push(event);
            }
        }

        assert_eq!(events.len(), 3);

        let OrderEventAny::Canceled(canceled) = &events[2] else {
            panic!("expected Canceled")
        };

        assert_eq!(
            canceled.ts_event,
            timestamp(&source.last_update_time).unwrap()
        );
    }

    #[rstest]
    #[case(
        None,
        "Kalshi reduce-only requires a strategy-owned canonical position"
    )]
    #[case(
        Some("-2.00"),
        "Kalshi reduce-only side does not reduce the canonical position"
    )]
    #[case(
        Some("1.00"),
        "Kalshi reduce-only quantity exceeds the canonical position"
    )]
    fn canonical_reduction_capacity_is_independent_of_account_capacity(
        #[case] canonical: Option<&str>,
        #[case] reason: &str,
    ) {
        let instrument = instrument();
        let mut state = PrivateState::new();
        state.positions.insert(instrument.id, Decimal::from(5));
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.25"))
            .price(Price::from("0.600000"))
            .time_in_force(TimeInForce::Ioc)
            .reduce_only(true)
            .build();
        let error = state
            .check_reduction(&order, canonical.map(|qty| qty.parse().unwrap()))
            .unwrap_err();
        assert_eq!(error.to_string(), reason);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn externally_claimable_orders_cannot_consume_canonical_reduction_capacity(
        #[case] tracked: bool,
    ) {
        let instrument = instrument();
        let mut state = PrivateState::new();
        state.positions.insert(instrument.id, Decimal::from(5));

        if tracked {
            let pending = OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument.id)
                .client_order_id("external-pending".into())
                .strategy_id(StrategyId::external())
                .side(OrderSide::Sell)
                .quantity(Quantity::from("1.00"))
                .price(Price::from("0.600000"))
                .build();
            state.restore(pending);
        } else {
            state
                .external_leaves
                .insert((instrument.id, OrderSide::Sell), Decimal::ONE);
        }

        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .strategy_id("OWNER-001".into())
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.25"))
            .price(Price::from("0.600000"))
            .time_in_force(TimeInForce::Ioc)
            .reduce_only(true)
            .build();
        let error = state
            .check_reduction(&order, Some(Decimal::from(2)))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Kalshi reduce-only requires resolved external orders on its reducing side"
        );
    }

    #[rstest]
    #[case(false, true)]
    #[case(true, false)]
    fn unresolved_strategy_order_excludes_competing_reduction_flow(
        #[case] pending_reduce: bool,
        #[case] next_reduce: bool,
    ) {
        let instrument = instrument();
        let mut state = PrivateState::new();
        state.positions.insert(instrument.id, Decimal::from(5));
        let pending = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .client_order_id("flow-pending".into())
            .quantity(Quantity::from("0.25"))
            .price(Price::from("0.600000"))
            .side(OrderSide::Sell)
            .time_in_force(TimeInForce::Ioc)
            .reduce_only(pending_reduce)
            .build();
        let next = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .client_order_id("flow-next".into())
            .quantity(Quantity::from("0.25"))
            .price(Price::from("0.600000"))
            .side(OrderSide::Buy)
            .time_in_force(TimeInForce::Ioc)
            .reduce_only(next_reduce)
            .build();
        state.restore(pending);
        assert_eq!(
            state.check_position_flow(&next).unwrap_err().to_string(),
            "Kalshi reduce-only requires exclusive strategy-instrument order flow"
        );
    }

    #[rstest]
    fn late_mutation_rejection_preserves_the_current_command() {
        let definition = instrument();
        let order = submitted(&definition, OrderSide::Buy, "change-correlation");
        let mut private = state(order.clone(), &definition);
        let (emitter, mut output) = emitter();
        private
            .acknowledge(
                order.client_order_id(),
                "venue-a".into(),
                UnixNanos::from(3),
                Decimal::ZERO,
                &emitter,
                None,
            )
            .unwrap();
        output.try_recv().unwrap();
        let current = private.orders[&order.client_order_id()].order.clone();

        let old = CancelOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            current.venue_order_id(),
            UUID4::new(),
            UnixNanos::from(4),
            None,
            None,
            None,
        );

        let mut next = old.clone();
        next.command_id = UUID4::new();
        private.mutations.insert(
            order.client_order_id(),
            PendingMutation {
                command_id: next.command_id,
                causation_id: next.command_id,
                started: UnixNanos::from(5),
                dispatched: true,
                acknowledgement: None,
                terms: None,
            },
        );

        private
            .resolve_mutation(
                &Command::Cancel(old, None),
                &current,
                "Old failure",
                false,
                &emitter,
            )
            .unwrap();
        assert!(output.try_recv().is_err());
        assert_eq!(private.orders[&order.client_order_id()].order, current);
        assert_eq!(
            private.mutations[&order.client_order_id()].command_id,
            next.command_id
        );
        private
            .resolve_mutation(
                &Command::Cancel(next.clone(), None),
                &current,
                "Invalid parameters",
                false,
                &emitter,
            )
            .unwrap();

        let ExecutionEvent::Order(OrderEventAny::CancelRejected(event)) =
            output.try_recv().unwrap()
        else {
            panic!("expected cancel rejection")
        };

        assert_eq!(event.causation_id, Some(next.command_id));
        assert_eq!(event.trader_id, current.trader_id());
        assert_eq!(event.strategy_id, current.strategy_id());
        assert_eq!(event.instrument_id, current.instrument_id());
        assert_eq!(event.client_order_id, current.client_order_id());
        assert_eq!(event.venue_order_id, current.venue_order_id());
        assert_eq!(event.account_id, Some(emitter.account_id()));
        assert_eq!(event.reason.as_str(), "Invalid parameters");
        assert_eq!(
            private.orders[&order.client_order_id()].order.status(),
            OrderStatus::Accepted
        );
        assert!(!private.mutations.contains_key(&order.client_order_id()));
    }

    #[rstest]
    fn mutation_outcome_preserves_venue_freshness(#[values(false, true)] denied: bool) {
        let definition = instrument();
        let order = submitted(&definition, OrderSide::Buy, "change-freshness");
        let mut private = state(order.clone(), &definition);
        let (emitter, mut output) = emitter();
        let id = order.client_order_id();
        private.ledger.reserve(id, Decimal::new(12, 1)).unwrap();
        private
            .acknowledge(
                id,
                "venue-a".into(),
                UnixNanos::from(3),
                Decimal::ZERO,
                &emitter,
                None,
            )
            .unwrap();
        output.try_recv().unwrap();
        let accepted = private.orders[&id].order.clone();

        let command_id = UUID4::new();

        let pending = OrderPendingCancel::new(
            order.trader_id(),
            order.strategy_id(),
            definition.id,
            id,
            Some(emitter.account_id()),
            UUID4::new(),
            UnixNanos::from(20),
            UnixNanos::from(20),
            false,
            accepted.venue_order_id(),
            Some(command_id),
        );

        private
            .orders
            .get_mut(&id)
            .unwrap()
            .order
            .apply(OrderEventAny::PendingCancel(pending))
            .unwrap();
        let command = Command::Cancel(
            CancelOrder::new(
                order.trader_id(),
                None,
                order.strategy_id(),
                definition.id,
                id,
                accepted.venue_order_id(),
                command_id,
                UnixNanos::from(20),
                None,
                None,
                None,
            ),
            None,
        );
        private.mutations.insert(
            id,
            PendingMutation {
                command_id: command.id(),
                causation_id: command.causation_id(),
                started: UnixNanos::from(20),
                dispatched: false,
                acknowledgement: None,
                terms: None,
            },
        );

        private
            .resolve_mutation(&command, &accepted, "Not ready", denied, &emitter)
            .unwrap();

        let ExecutionEvent::Order(event) = output.try_recv().unwrap() else {
            panic!("expected rejection")
        };

        let mut cached = accepted;
        cached.apply(event.clone()).unwrap();
        private.restore(cached);
        let mut venue = source(&definition, OrderSide::Buy);
        venue.order_id = "venue-a".into();
        venue.client_order_id = id.to_string();
        venue.status = VenueStatus::Canceled;
        venue.fill_count_fp = FixedPoint(Decimal::ZERO);
        venue.remaining_count_fp = FixedPoint(Decimal::ZERO);
        venue.yes_price_dollars = FixedPoint(Decimal::new(6, 1));
        venue.no_price_dollars = FixedPoint(Decimal::new(4, 1));
        venue.created_time = Field::Value(jiff::Timestamp::from_nanosecond(2).unwrap());
        venue.last_update_time = Field::Value(jiff::Timestamp::from_nanosecond(4).unwrap());
        let plan = private
            .plan_order(&venue, &[], &definition, &emitter, UnixNanos::from(30))
            .unwrap();
        assert_eq!(event.ts_event(), UnixNanos::from(3));
        assert_eq!(private.orders[&id].order.ts_last(), UnixNanos::from(3));
        assert!(
            plan.is_some(),
            "venue cancellation was discarded after rejection"
        );
        private.apply_plans(vec![plan.unwrap()], &emitter).unwrap();
        assert_eq!(private.orders[&id].order.status(), OrderStatus::Canceled);
        assert_eq!(
            private.ledger.balance().unwrap().locked.as_decimal(),
            Decimal::ZERO
        );
    }

    #[rstest]
    fn test_derived_cancel_refusal_resolves_child_command_id(#[values(false, true)] denied: bool) {
        let definition = instrument();
        let order = submitted(&definition, OrderSide::Buy, "derived-cancel");
        let mut private = state(order.clone(), &definition);
        let (emitter, mut output) = emitter();
        let id = order.client_order_id();
        private.ledger.reserve(id, Decimal::new(12, 1)).unwrap();
        private
            .acknowledge(
                id,
                "venue-a".into(),
                UnixNanos::from(3),
                Decimal::ZERO,
                &emitter,
                None,
            )
            .unwrap();
        output.try_recv().unwrap();
        let accepted = private.orders[&id].order.clone();

        let batch_id = UUID4::new();
        let child_command_id = UUID4::new();

        let pending = OrderPendingCancel::new(
            order.trader_id(),
            order.strategy_id(),
            definition.id,
            id,
            Some(emitter.account_id()),
            UUID4::new(),
            UnixNanos::from(20),
            UnixNanos::from(20),
            false,
            accepted.venue_order_id(),
            Some(child_command_id),
        );

        private
            .orders
            .get_mut(&id)
            .unwrap()
            .order
            .apply(OrderEventAny::PendingCancel(pending))
            .unwrap();

        let command = Command::Cancel(
            CancelOrder::new(
                order.trader_id(),
                None,
                order.strategy_id(),
                definition.id,
                id,
                accepted.venue_order_id(),
                child_command_id,
                UnixNanos::from(20),
                None,
                None,
                Some(batch_id),
            ),
            None,
        );
        private.mutations.insert(
            id,
            PendingMutation {
                command_id: command.id(),
                causation_id: command.causation_id(),
                started: UnixNanos::from(20),
                dispatched: true,
                acknowledgement: None,
                terms: None,
            },
        );

        private
            .resolve_mutation(&command, &accepted, "Cancel refused", denied, &emitter)
            .unwrap();

        let ExecutionEvent::Order(event) = output.try_recv().unwrap() else {
            panic!("expected cancel refusal event");
        };

        assert_eq!(event.causation_id(), Some(child_command_id));
        assert_ne!(event.causation_id(), Some(batch_id));
        assert_eq!(private.orders[&id].order.status(), OrderStatus::Accepted);
    }
}
