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

use std::{cell::RefCell, rc::Rc, time::Duration};

use async_trait::async_trait;
use cucumber::{World, cli::Parser as _, given, then, when, writer::Stats as _};
use nautilus_common::{
    cache::Cache,
    clients::ExecutionClient,
    clock::{Clock, VirtualClock},
    messages::execution::{
        GenerateFillReports, GenerateOrderStatusReport, GenerateOrderStatusReports,
        GeneratePositionStatusReports, QueryOrder,
    },
};
use nautilus_core::{DurationNanos, Params, UnixNanos};
use nautilus_execution::engine::ExecutionEngine;
use nautilus_live::{
    execution::submission::{
        SubmissionRecoveryExhausted, SubmissionRecoveryPolicy, SubmissionRecoverySource,
    },
    manager::{ExecutionManager, ExecutionManagerConfig},
};
use nautilus_model::{
    accounts::{AccountAny, stubs::cash_account_million_usd},
    enums::{LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType, PositionSide, TimeInForce},
    events::{OrderEventAny, account::stubs::cash_account_state_million_usd},
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, StrategyId, TradeId, Venue, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny, stubs::equity_aapl},
    orders::{
        Order, OrderAny, OrderTestBuilder,
        stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
    },
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, MarginBalance, Money, Price, Quantity},
};
use rust_decimal::Decimal;

const ACCOUNT: &str = "XNAS-001";
const SECOND_ACCOUNT: &str = "XNAS-002";
const NOW: DurationNanos = DurationNanos::from_mins(120);

#[derive(Debug, World)]
struct RuntimeWorld(Box<RuntimeState>);

#[derive(Debug)]
struct RuntimeState {
    instrument: InstrumentAny,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    engine: ExecutionEngine,
    config: ExecutionManagerConfig,
    manager: Option<ExecutionManager>,
    venue: VenueScript,
    second_venue: VenueScript,
}

impl Default for RuntimeWorld {
    fn default() -> Self {
        let instrument: InstrumentAny = equity_aapl().into();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock
            .borrow_mut()
            .advance_time(UnixNanos::from(NOW.as_u64()), true);
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        let venue = VenueScript::new(ACCOUNT);
        let second_venue = VenueScript::new(SECOND_ACCOUNT);
        let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), None);

        for venue in [&venue, &second_venue] {
            let mut account = cash_account_state_million_usd("1000000 USD", "0 USD", "1000000 USD");
            account.account_id = venue.account_id;
            cache
                .borrow_mut()
                .add_account(AccountAny::Cash(cash_account_million_usd(account)))
                .unwrap();
            engine.register_client(Box::new(venue.clone())).unwrap();
        }

        Self(Box::new(RuntimeState {
            instrument,
            clock,
            cache,
            engine,
            config: ExecutionManagerConfig {
                open_check_threshold_ns: DurationNanos::ZERO,
                single_order_query_delay_ms: 0,
                position_check_threshold_ns: DurationNanos::ZERO,
                ..Default::default()
            },
            manager: None,
            venue,
            second_venue,
        }))
    }
}

impl RuntimeState {
    fn manager(&mut self) -> &mut ExecutionManager {
        self.manager.get_or_insert_with(|| {
            ExecutionManager::new(self.clock.clone(), self.cache.clone(), self.config.clone())
                .unwrap()
        })
    }

    fn add_order(
        &self,
        id: &str,
        strategy_id: StrategyId,
        venue: &VenueScript,
        quantity: u32,
        accepted: Option<UnixNanos>,
    ) -> OrderAny {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(ClientOrderId::from(id))
            .strategy_id(strategy_id)
            .instrument_id(self.instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from(quantity))
            .price(Price::from("180.00"))
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, venue.account_id))
            .unwrap();

        if let Some(ts_event) = accepted {
            let OrderEventAny::Accepted(mut event) =
                TestOrderEventStubs::accepted(&order, venue.account_id, venue_order_id(id))
            else {
                unreachable!();
            };

            event.ts_event = ts_event;
            order.apply(OrderEventAny::Accepted(event)).unwrap();
        }

        self.cache
            .borrow_mut()
            .add_order(order.clone(), None, Some(venue.client_id()), false)
            .unwrap();
        order
    }

    fn order(&self, id: &str) -> OrderAny {
        self.cache
            .borrow()
            .order(&ClientOrderId::from(id))
            .unwrap()
            .clone()
    }

    async fn poll_open_orders(&mut self) {
        let venue = self.venue.clone();
        for event in self.manager().check_open_orders(&[&venue]).await {
            self.engine.process(&event);
        }
    }

    async fn poll_positions(&mut self, both_accounts: bool) {
        let venue = self.venue.clone();
        let second_venue = self.second_venue.clone();
        let clients: &[&dyn ExecutionClient] = if both_accounts {
            &[&venue, &second_venue]
        } else {
            &[&venue]
        };

        for event in self.manager().check_positions_consistency(clients).await {
            self.engine.process(&event);
        }
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn reconciliation_runtime() {
    let cli = cucumber::cli::Opts::parse_from(["spec"]);
    let writer = RuntimeWorld::cucumber()
        .with_cli::<cucumber::cli::Empty>(cli)
        .max_concurrent_scenarios(1)
        .fail_on_skipped()
        .run(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/spec/features/reconciliation_runtime.feature"
        ))
        .await;
    assert!(!writer.execution_has_failed(), "runtime scenarios failed");
    assert!(
        writer.passed_steps() > 0,
        "no runtime scenarios matched the filter"
    );
}

#[given(expr = "AAPL order {word} is submitted with a {int}-check RetainUnresolved budget")]
fn submitted(world: &mut RuntimeWorld, id: String, checks: u32) {
    let state = &mut *world.0;
    state.config.inflight_threshold_ms = 100;
    state.config.inflight_max_retries = checks;
    state.config.submission_recovery_policy = SubmissionRecoveryPolicy::RetainUnresolved;
    let order = state.add_order(&id, StrategyId::from("S-001"), &state.venue, 5, None);
    let client_id = state.venue.client_id();
    state
        .manager()
        .register_submission(order.init_event(), Some(client_id));
}

#[when("three in-flight checks pass without an acknowledgement")]
async fn run_recovery(world: &mut RuntimeWorld) {
    run_inflight_checks(&mut world.0, 3).await;
}

#[when("two more in-flight checks and an open-order poll find no venue evidence")]
async fn run_more_recovery(world: &mut RuntimeWorld) {
    run_inflight_checks(&mut world.0, 2).await;
    world.0.poll_open_orders().await;
    assert!(world.0.venue.reports.borrow().targeted.is_empty());
}

async fn run_inflight_checks(state: &mut RuntimeState, checks: u32) {
    let elapsed = Duration::from_millis(101);
    for _ in 0..checks {
        tokio::time::advance(elapsed).await;
        let now = state.clock.borrow().timestamp_ns();
        state
            .clock
            .borrow_mut()
            .advance_time(now + DurationNanos::from_millis(101), true);
        let result = state.manager().check_inflight_orders();
        for query in result.queries {
            state.engine.execute(query);
        }

        for event in result.events {
            state.engine.process(&event);
        }
    }
}

#[then(regex = r"^the execution client (?:receives|still has only) two queries for (\S+)$")]
fn recovery_queries(world: &mut RuntimeWorld, id: String) {
    let requests = world.0.venue.reports.borrow();
    assert_eq!(requests.inflight.len(), 2);

    for query in &requests.inflight {
        assert_eq!(query.client_id, Some(world.0.venue.client_id()));
        assert_eq!(query.instrument_id, world.0.instrument.id());
        assert_eq!(query.client_order_id, ClientOrderId::from(id.as_str()));
        assert_eq!(query.venue_order_id, None);
    }
}

#[then(expr = "recovery records one exhaustion diagnostic for {word} at check {int}")]
fn recovery_exhaustion(world: &mut RuntimeWorld, id: String, count: u32) {
    let state = &mut *world.0;
    let order = state.order(&id);

    let expected = SubmissionRecoveryExhausted {
        trader_id: order.trader_id(),
        strategy_id: order.strategy_id(),
        instrument_id: order.instrument_id(),
        client_id: Some(state.venue.client_id()),
        client_order_id: order.client_order_id(),
        source: SubmissionRecoverySource::Inflight,
        retry_count: count,
        ts_event: state.clock.borrow().timestamp_ns(),
    };

    assert_eq!(
        state.manager().take_submission_recovery_exhaustions(),
        vec![expected]
    );
}

#[then("recovery records no further exhaustion diagnostic")]
fn no_recovery_exhaustion(world: &mut RuntimeWorld) {
    assert!(
        world
            .0
            .manager()
            .take_submission_recovery_exhaustions()
            .is_empty()
    );
}

#[when(expr = "the venue sends an acceptance for {word}")]
fn late_acceptance(world: &mut RuntimeWorld, id: String) {
    let state = &mut *world.0;
    let order = state.order(&id);
    state.engine.process(&TestOrderEventStubs::accepted(
        &order,
        state.venue.account_id,
        venue_order_id(&id),
    ));
    state
        .manager()
        .confirm_submission_outcome(&order.client_order_id());
    assert_eq!(state.order(&id).venue_order_id(), Some(venue_order_id(&id)));
}

#[given(regex = r"^the cache has accepted AAPL order (\S+) from (\d+) minutes? ago$")]
fn accepted(world: &mut RuntimeWorld, id: String, age: u64) {
    let state = &world.0;
    let ts_event = state
        .clock
        .borrow()
        .timestamp_ns()
        .saturating_sub(DurationNanos::from_mins(age));
    state.add_order(
        &id,
        StrategyId::from("S-001"),
        &state.venue,
        5,
        Some(ts_event),
    );
}

#[given(regex = r"^the targeted lookup threshold is (\d+) open-order omissions?$")]
fn set_omissions(world: &mut RuntimeWorld, omissions: u32) {
    world.0.config.open_check_missing_retries = omissions;
}

#[given(
    expr = "open-only polling looks back {int} minutes with at most {int} targeted lookup per cycle"
)]
fn set_query_limits(world: &mut RuntimeWorld, minutes: u64, limit: u32) {
    world.0.config.open_check_lookback_mins = Some(minutes);
    world.0.config.max_single_order_queries_per_cycle = limit;
}

#[when("an open-order poll omits all orders")]
async fn poll_open_orders(world: &mut RuntimeWorld) {
    world.0.poll_open_orders().await;
}

#[then(expr = "targeted lookups for {word} total {int}")]
fn targeted_requests(world: &mut RuntimeWorld, id: String, count: usize) {
    let requests = world.0.venue.reports.borrow();
    let client_order_id = ClientOrderId::from(id.as_str());
    let matching: Vec<_> = requests
        .targeted
        .iter()
        .filter(|q| q.client_order_id == Some(client_order_id))
        .collect();
    assert_eq!(matching.len(), count);

    for query in matching {
        assert_eq!(query.instrument_id, Some(world.0.instrument.id()));
        assert_eq!(query.venue_order_id, Some(venue_order_id(&id)));
    }
}

#[then(expr = "AAPL order {word} is {word} with {int} shares filled")]
fn order_state(world: &mut RuntimeWorld, id: String, status: OrderStatus, filled: u32) {
    let order = world.0.order(&id);
    assert_eq!(order.status(), status);
    assert_eq!(order.filled_qty(), Quantity::from(filled));
}

#[when(expr = "a targeted lookup reports {word} as FILLED without any trade")]
async fn filled_status(world: &mut RuntimeWorld, id: String) {
    let state = &mut *world.0;
    let order = state.order(&id);
    let now = state.clock.borrow().timestamp_ns();
    let venue_id = venue_order_id(&id);
    let report = OrderStatusReport::new(
        state.venue.account_id,
        state.instrument.id(),
        Some(order.client_order_id()),
        venue_id,
        OrderSide::Buy.into(),
        order.order_type(),
        TimeInForce::Gtc,
        OrderStatus::Filled,
        order.quantity(),
        order.quantity(),
        order.ts_last(),
        now,
        now,
        None,
    )
    .with_price(Price::from("180.00"))
    .with_avg_px(180.into());
    state.venue.reports.borrow_mut().order_report = Some(report);
    state.poll_open_orders().await;
}

#[when(expr = "the venue returns authoritative trade {word} for {word} on the next poll")]
async fn delayed_fill(world: &mut RuntimeWorld, trade: String, id: String) {
    let state = &mut *world.0;
    let order = state.order(&id);
    let now = state.clock.borrow().timestamp_ns();

    let fill = FillReport::new(
        state.venue.account_id,
        state.instrument.id(),
        venue_order_id(&id),
        TradeId::from(trade.as_str()),
        OrderSide::Buy,
        Quantity::from(5),
        Price::from("180.00"),
        Money::from("1.25 USD"),
        LiquiditySide::Maker,
        Some(order.client_order_id()),
        None,
        now,
        now,
        None,
    );

    state.venue.reports.borrow_mut().fill_report = Some(fill);
    state.poll_open_orders().await;
}

#[then(expr = "fill requests for {word} total {int}")]
fn fill_requests(world: &mut RuntimeWorld, id: String, count: usize) {
    let requests = world.0.venue.reports.borrow();
    assert_eq!(requests.fills.len(), count);

    for query in &requests.fills {
        assert_eq!(query.venue_order_id, Some(venue_order_id(&id)));
        assert_eq!(query.instrument_id, Some(world.0.instrument.id()));
    }
}

#[when(expr = "the private execution stream repeats trade {word}")]
fn replay_fill(world: &mut RuntimeWorld, trade: String) {
    let state = &mut *world.0;
    let fill = state.venue.reports.borrow().fill_report.clone().unwrap();
    assert_eq!(fill.trade_id, TradeId::from(trade.as_str()));
    let order = state.order(fill.client_order_id.unwrap().as_str());
    let event = OrderFilledTestBuilder::new(&order, &state.instrument)
        .trade_id(fill.trade_id)
        .last_qty(fill.last_qty)
        .last_px(fill.last_px)
        .commission(fill.commission)
        .liquidity_side(fill.liquidity_side)
        .ts_event(fill.ts_event)
        .without_position_id()
        .build();
    state.engine.process(&event);
}

#[then(
    regex = r"^trade (\S+) accounts for (\d+) AAPL shares at (\S+) USD and (\S+) USD commission$"
)]
fn position_trade(
    world: &mut RuntimeWorld,
    trade: String,
    shares: u32,
    price: String,
    commission: String,
) {
    let cache = world.0.cache.borrow();
    let positions = cache.positions_open(None, None, None, None, None);

    let [position] = positions.as_slice() else {
        panic!("expected one position, found {positions:?}");
    };

    assert_eq!(position.account_id, world.0.venue.account_id);
    assert_eq!(position.instrument_id, world.0.instrument.id());
    assert_eq!(position.quantity, Quantity::from(shares));
    assert_eq!(
        position.trade_ids.iter().copied().collect::<Vec<_>>(),
        vec![TradeId::from(trade.as_str())]
    );
    assert_eq!(position.avg_px_open, price.parse::<Decimal>().unwrap());
    assert_eq!(
        position.commissions(),
        vec![Money::from(format!("{commission} USD").as_str())]
    );
}

#[then(expr = "the execution client receives a bulk request covering the last {int} minutes")]
fn bulk_request(world: &mut RuntimeWorld, minutes: u64) {
    let requests = world.0.venue.reports.borrow();

    let [query] = requests.bulk.as_slice() else {
        panic!("expected one bulk request, found {:?}", requests.bulk);
    };

    let now = world.0.clock.borrow().timestamp_ns();
    assert!(query.open_only);
    assert_eq!(
        query.start,
        Some(now.saturating_sub(DurationNanos::from_mins(minutes)))
    );
    assert_eq!(query.ts_init, now);
}

#[then("the execution client receives one targeted lookup for a recent order")]
fn first_targeted_request(world: &mut RuntimeWorld) {
    let requests = world.0.venue.reports.borrow();

    let [query] = requests.targeted.as_slice() else {
        panic!(
            "expected one targeted lookup, found {:?}",
            requests.targeted
        );
    };

    let id = query.client_order_id.unwrap();
    assert!(matches!(id.as_str(), "O-1" | "O-2"), "queried {id}");
}

#[given(expr = "the cache holds {int} AAPL shares in account {word}")]
fn cached_position(world: &mut RuntimeWorld, shares: u32, account: AccountId) {
    let state = &mut *world.0;
    let venue = match account.as_str() {
        ACCOUNT => &state.venue,
        SECOND_ACCOUNT => &state.second_venue,
        _ => panic!("unexpected account {account}"),
    };

    let order = state.add_order(
        &format!("O-{account}"),
        StrategyId::external(),
        venue,
        shares,
        Some(UnixNanos::from(1)),
    );
    let fill = OrderFilledTestBuilder::new(&order, &state.instrument)
        .last_qty(Quantity::from(shares))
        .last_px(Price::from("180.00"))
        .without_position_id()
        .build();
    state.engine.process(&fill);
}

#[when(regex = "^the responsible client's position poll returns (.+)$")]
async fn position_poll(world: &mut RuntimeWorld, response: String) {
    let state = &mut *world.0;

    {
        let mut script = state.venue.reports.borrow_mut();

        match response.as_str() {
            "an explicit flat report" => {
                let now = state.clock.borrow().timestamp_ns();
                script.position_report = Some(PositionStatusReport::new(
                    state.venue.account_id,
                    state.instrument.id(),
                    PositionSide::Flat,
                    Quantity::from(0),
                    now,
                    now,
                    None,
                    None,
                    None,
                ));
                script.position_coverage = false;
            }
            "an omission with full coverage" => {}
            "an omission with no coverage" => script.position_coverage = false,
            "a query error" => script.position_error = true,
            _ => panic!("unexpected response {response}"),
        }
    }

    state.poll_positions(false).await;
}

#[when(
    "the first client omits its position without coverage and the second omits with full coverage"
)]
async fn both_position_polls(world: &mut RuntimeWorld) {
    world.0.venue.reports.borrow_mut().position_coverage = false;
    world.0.poll_positions(true).await;
}

#[then(expr = "account {word} has {int} open AAPL shares")]
fn open_shares(world: &mut RuntimeWorld, account: AccountId, shares: u32) {
    let cache = world.0.cache.borrow();
    let instrument_id = world.0.instrument.id();
    let positions = cache.positions_open(None, Some(&instrument_id), None, Some(&account), None);

    if shares == 0 {
        assert!(
            positions.is_empty(),
            "unexpected exposure for {account}: {positions:?}"
        );
        let positions =
            cache.positions_closed(None, Some(&instrument_id), None, Some(&account), None);

        let [position] = positions.as_slice() else {
            panic!("expected one closed position for {account}, found {positions:?}");
        };

        assert_eq!(position.quantity, Quantity::from(0));
    } else {
        let [position] = positions.as_slice() else {
            panic!("expected one open position for {account}, found {positions:?}");
        };

        assert_eq!(position.side, PositionSide::Long);
        assert_eq!(position.quantity, Quantity::from(shares));
    }
}

fn venue_order_id(id: &str) -> VenueOrderId {
    VenueOrderId::from(format!("V-{id}").as_str())
}

#[derive(Clone, Debug)]
struct VenueScript {
    account_id: AccountId,
    reports: Rc<RefCell<ScriptedReports>>,
}

#[derive(Debug, Default)]
struct ScriptedReports {
    bulk: Vec<GenerateOrderStatusReports>,
    targeted: Vec<GenerateOrderStatusReport>,
    fills: Vec<GenerateFillReports>,
    inflight: Vec<QueryOrder>,
    order_report: Option<OrderStatusReport>,
    fill_report: Option<FillReport>,
    position_report: Option<PositionStatusReport>,
    position_error: bool,
    position_coverage: bool,
}

impl VenueScript {
    fn new(account: &str) -> Self {
        Self {
            account_id: AccountId::from(account),
            reports: Rc::new(RefCell::new(ScriptedReports {
                position_coverage: true,
                ..Default::default()
            })),
        }
    }
}

#[async_trait(?Send)]
impl ExecutionClient for VenueScript {
    fn is_connected(&self) -> bool {
        true
    }

    fn client_id(&self) -> ClientId {
        ClientId::from(self.account_id.as_str())
    }

    fn account_id(&self) -> AccountId {
        self.account_id
    }

    fn venue(&self) -> Venue {
        Venue::from("XNAS")
    }

    fn oms_type(&self) -> OmsType {
        OmsType::Netting
    }

    fn get_account(&self) -> Option<AccountAny> {
        None
    }

    fn generate_account_state(
        &self,
        _balances: Vec<AccountBalance>,
        _margins: Vec<MarginBalance>,
        _reported: bool,
        _ts_event: UnixNanos,
        _info: Option<Params>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn start(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn requires_authoritative_fills(&self) -> bool {
        true
    }

    fn provides_bulk_position_coverage(&self, _instrument_id: InstrumentId) -> bool {
        self.reports.borrow().position_coverage
    }

    fn query_order(&self, query: QueryOrder) -> anyhow::Result<()> {
        self.reports.borrow_mut().inflight.push(query);
        Ok(())
    }

    async fn generate_order_status_reports(
        &self,
        request: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        self.reports.borrow_mut().bulk.push(request.clone());
        Ok(Vec::new())
    }

    async fn generate_order_status_report(
        &self,
        request: &GenerateOrderStatusReport,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let mut reports = self.reports.borrow_mut();
        reports.targeted.push(request.clone());
        Ok(reports.order_report.clone())
    }

    async fn generate_fill_reports(
        &self,
        request: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        let mut reports = self.reports.borrow_mut();
        reports.fills.push(request);
        Ok(reports.fill_report.iter().cloned().collect())
    }

    async fn generate_position_status_reports(
        &self,
        _request: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        let reports = self.reports.borrow();
        anyhow::ensure!(!reports.position_error, "position query failed");
        Ok(reports.position_report.iter().cloned().collect())
    }
}
