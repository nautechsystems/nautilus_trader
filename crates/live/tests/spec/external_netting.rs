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

use std::{sync::atomic::Ordering, time::Duration};

use cucumber::{gherkin::Step, given, then, when};
use indexmap::IndexSet;
use nautilus_common::{cache::Cache, live::dst};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_live::{
    builder::LiveNodeBuilder,
    execution::{config::ExecutionManagerConfig, manager::ExecutionManager},
    node::{LiveNode, NodeState},
};
use nautilus_model::{
    enums::{OmsType, OrderSide, OrderStatus, OrderType, PositionSide},
    events::{OrderEventAny, OrderFilled},
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId, Venue,
        VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny, OrderTestBuilder, stubs::OrderFilledTestBuilder},
    position::Position,
    reports::{ExecutionMassStatus, PositionStatusReport},
    types::{Price, Quantity},
};

use super::{
    PositionObservation, StartupWorld, accept_order, build_startup_node, es_contract,
    position_report, record_startup, start_and_stop_replay_node, start_configured_node,
    startup::{
        StartupMassStatusBehavior, StartupMassStatusClientState,
        StartupMassStatusExecutionClientConfig, StartupMassStatusExecutionClientFactory,
        add_startup_margin_account,
    },
};

const LEGACY_OPEN: &str = "O-LEGACY-OPEN";
const PROJECTED_OPEN: &str = "O-PROJECTED-OPEN";
const REDUCE: &str = "O-REDUCE";

#[derive(Debug)]
pub(super) struct ExternalNetting {
    brokers: [Broker; 2],
    legacy_owner: Option<AccountId>,
    positions: Vec<Position>,
    orders: Vec<(OrderAny, Option<PositionId>)>,
    rejected_order: Option<ClientOrderId>,
}

impl ExternalNetting {
    pub(super) fn primary_account(&self) -> AccountId {
        self.brokers[0].report.account_id
    }

    pub(super) fn add_clients(&self, mut builder: LiveNodeBuilder) -> LiveNodeBuilder {
        for broker in &self.brokers {
            let status = broker.mass_status();
            let factory = StartupMassStatusExecutionClientFactory::new(
                broker.state.clone(),
                StartupMassStatusBehavior::Available,
            )
            .with_identity(status.client_id, status.account_id, status.venue)
            .with_oms_type(OmsType::Netting)
            .with_handles_all_order_venues();
            *broker.state.mass_status.lock() = Some(status);
            builder = builder
                .add_exec_client(
                    Some(broker.client_id().to_string()),
                    Box::new(factory),
                    Box::new(StartupMassStatusExecutionClientConfig),
                )
                .unwrap();
        }

        builder
    }

    pub(super) fn populate_cache(&self, node: &LiveNode, instrument: &InstrumentAny) {
        add_startup_margin_account(
            node,
            self.brokers[1].report.account_id,
            instrument.quote_currency(),
        );

        if let Some(owner) = self.legacy_owner {
            let report = &self.broker(owner).report;
            let price =
                Price::from_decimal_dp(report.avg_px_open.unwrap(), instrument.price_precision())
                    .unwrap();
            let (mut order, mut fill) = market_execution(
                node,
                instrument,
                owner,
                LEGACY_OPEN,
                report.quantity,
                price,
                false,
            );
            let id = legacy_position_id(instrument.id());
            fill.position_id = Some(id);
            order.apply(OrderEventAny::Filled(fill.clone())).unwrap();
            let cache = node.kernel().cache();
            let mut cache = cache.borrow_mut();
            cache.add_order(order, Some(id), None, false).unwrap();
            cache
                .add_position(&Position::new(instrument, fill), OmsType::Netting)
                .unwrap();
        }
    }

    pub(super) fn record(&mut self, cache: &Cache) {
        self.positions = cache
            .positions_open(None, None, None, None, None)
            .iter()
            .map(|position| {
                assert_eq!(cache.oms_type(&position.id), Some(OmsType::Netting));
                (**position).clone()
            })
            .collect();

        self.orders = cache
            .orders(None, None, None, None, None)
            .into_iter()
            .map(|order| {
                (
                    order.clone(),
                    cache.position_id(&order.client_order_id()).copied(),
                )
            })
            .collect();
    }

    fn broker(&self, account: AccountId) -> &Broker {
        self.brokers
            .iter()
            .find(|broker| broker.report.account_id == account)
            .unwrap()
    }

    fn position(&self, account: AccountId) -> &Position {
        let mut positions = self
            .positions
            .iter()
            .filter(|position| position.account_id == account);
        let position = positions
            .next()
            .expect("Expected the account's recovered position");
        assert!(
            positions.next().is_none(),
            "Expected one position for {account}"
        );
        position
    }

    fn order(&self, id: ClientOrderId) -> &(OrderAny, Option<PositionId>) {
        self.orders
            .iter()
            .find(|(order, _)| order.client_order_id() == id)
            .unwrap()
    }
}

#[derive(Debug)]
struct Broker {
    report: PositionStatusReport,
    state: StartupMassStatusClientState,
}

impl Broker {
    fn client_id(&self) -> ClientId {
        ClientId::from(self.report.account_id.get_issuer().as_str())
    }

    fn mass_status(&self) -> ExecutionMassStatus {
        let account = self.report.account_id;

        let mut status = ExecutionMassStatus::new(
            self.client_id(),
            account,
            account.get_issuer(),
            UnixNanos::default(),
            None,
        );

        status.add_position_reports(vec![self.report.clone()]);
        status
    }
}

#[given(regex = r"^these brokers report NETTING positions for (\S+)$")]
fn broker_positions(world: &mut StartupWorld, instrument_id: InstrumentId, step: &Step) {
    assert_eq!(instrument_id.venue, Venue::from("XCME"));

    let expiration = match instrument_id.symbol.as_str() {
        "ESZ21" => None,
        "ESH22" => Some("2022-03-18T00:00:00Z".parse().unwrap()),
        symbol => panic!("Unknown ES contract {symbol}"),
    };

    let InstrumentAny::FuturesContract(mut contract) =
        es_contract(instrument_id.symbol.as_str(), expiration)
    else {
        unreachable!()
    };

    contract.id = instrument_id;
    world.instrument = Some(InstrumentAny::FuturesContract(contract));

    let table = step
        .table
        .as_ref()
        .expect("Expected two broker position reports");

    let [header, first, second] = table.rows.as_slice() else {
        panic!("Expected a header and two broker positions");
    };

    let named_accounts = header == &["account", "contracts", "entry price (USD)"];
    assert!(named_accounts || header == &["contracts", "entry price (USD)"]);

    let brokers = [("BROKERA-001", first), ("BROKERB-001", second)].map(|(default, row)| {
        let (account, qty, price) = match row.as_slice() {
            [account, qty, price] if named_accounts => (account.as_str(), qty, price),
            [qty, price] if !named_accounts => (default, qty, price),
            _ => panic!("Expected position data with the same columns as the header"),
        };

        let quantity: Quantity = qty.parse().unwrap();

        Broker {
            report: position_report(
                account.into(),
                instrument_id,
                if quantity.is_zero() {
                    PositionSide::Flat
                } else {
                    PositionSide::Long
                },
                quantity,
                None,
                (price != "-").then(|| price.parse().unwrap()),
            ),
            state: StartupMassStatusClientState::default(),
        }
    });

    assert_ne!(brokers[0].report.account_id, brokers[1].report.account_id);
    world.client_state = brokers[0].state.clone();
    world.external_netting = Some(ExternalNetting {
        brokers,
        legacy_owner: None,
        positions: Vec::new(),
        orders: Vec::new(),
        rejected_order: None,
    });
}

#[when(regex = r"^the live node processes the (\d+)-contract report first using (start|run)$")]
async fn recover_in_report_order(
    world: &mut StartupWorld,
    first_qty: Quantity,
    entrypoint: String,
) {
    let mut node = build_startup_node(world, None, true);
    let clients = node.0.kernel().exec_engine().borrow().client_ids();
    let [a, b] = &mut world.external_netting.as_mut().unwrap().brokers;
    assert_eq!(clients.len(), 2);

    let (first, second) = if clients[0] == a.client_id() {
        (a, b)
    } else {
        (b, a)
    };

    assert_eq!(clients, [first.client_id(), second.client_id()]);

    // The builder registers clients from a hash map, so assign sizes in registration order
    if first.report.quantity != first_qty {
        let first_account = first.report.account_id;
        let second_account = second.report.account_id;
        std::mem::swap(&mut first.report, &mut second.report);
        first.report.account_id = first_account;
        second.report.account_id = second_account;
        *first.state.mass_status.lock() = Some(first.mass_status());
        *second.state.mass_status.lock() = Some(second.mass_status());
    }

    assert_eq!(first.report.quantity, first_qty);
    start_configured_node(world, &mut node.0, &entrypoint).await;
}

#[then("the strategy sees both broker positions at their reported size and price")]
fn both_accounts_recovered(world: &mut StartupWorld) {
    let observation = world.observation.borrow();
    let observation = observation.as_ref().expect("Expected strategy startup");
    let netting = world.external_netting.as_ref().unwrap();
    assert_eq!(observation.positions.len(), 2);
    assert_eq!(observation.orders_total, 2);
    assert!(observation.orders_open.is_empty());
    assert_eq!(netting.positions.len(), 2);

    for broker in &netting.brokers {
        let report = &broker.report;
        let position = netting.position(report.account_id);
        let price = report.avg_px_open.unwrap();
        assert_eq!(position.instrument_id, report.instrument_id);
        assert_eq!(position.strategy_id, StrategyId::external());
        assert_eq!(position.side, PositionSide::Long);
        assert_eq!(position.quantity, report.quantity);
        assert_eq!(position.avg_px_open, price);

        let [fill] = position.events.as_slice() else {
            panic!("Expected one recovery fill for {}", report.account_id);
        };

        assert_eq!(fill.account_id, report.account_id);
        assert_eq!(fill.last_qty, report.quantity);
        assert_eq!(fill.last_px.as_decimal(), price);
        assert!(broker.state.mass_status_requested.load(Ordering::Relaxed));
        assert!(
            observation
                .positions
                .contains(&PositionObservation::new(position, Some(OmsType::Netting)))
        );
    }
}

#[given(regex = r"^(\S+) already holds its reported position under the legacy EXTERNAL ID$")]
fn legacy_position(world: &mut StartupWorld, account: AccountId) {
    world.external_netting.as_mut().unwrap().legacy_owner = Some(account);
}

#[when(regex = r"^the live node starts and fills a reduce-only sell of (\d+) contract for (\S+)$")]
async fn reduce_recovered_position(world: &mut StartupWorld, qty: Quantity, account: AccountId) {
    let mut node = build_startup_node(world, None, false);
    let node = &mut node.0;
    start_running(node).await;
    let netting = world.external_netting.as_ref().unwrap();
    let report = &netting.broker(account).report;
    let instrument = world.instrument();
    let price =
        Price::from_decimal_dp(report.avg_px_open.unwrap(), instrument.price_precision()).unwrap();
    let (order, fill) = market_execution(node, instrument, account, REDUCE, qty, price, true);
    node.kernel()
        .cache()
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    node.kernel()
        .exec_engine()
        .borrow_mut()
        .process(&OrderEventAny::Filled(fill));
    let result = node.stop().await;
    record_startup(world, node, result);
}

#[then(
    regex = r"^(\S+) keeps its legacy ID and opening fill while (\S+) is reduced to (\d+) contracts$"
)]
fn legacy_history_and_reduction(
    world: &mut StartupWorld,
    legacy_account: AccountId,
    reduced_account: AccountId,
    qty: Quantity,
) {
    let netting = world.external_netting.as_ref().unwrap();
    assert_eq!(netting.positions.len(), 2);
    let legacy = netting.position(legacy_account);
    let expected = &netting.broker(legacy_account).report;
    assert_eq!(legacy.id, legacy_position_id(expected.instrument_id));
    assert_eq!(legacy.quantity, expected.quantity);
    assert_eq!(legacy.avg_px_open, expected.avg_px_open.unwrap());

    let [opening] = legacy.events.as_slice() else {
        panic!("Expected only the original legacy execution");
    };

    assert_eq!(opening.account_id, legacy_account);
    assert_eq!(opening.trade_id, TradeId::from(LEGACY_OPEN));

    let reduced = netting.position(reduced_account);
    let (sell, link) = netting.order(ClientOrderId::from(REDUCE));
    assert_ne!(reduced.id, legacy.id);
    assert_eq!(reduced.quantity, qty);
    assert_eq!(sell.status(), OrderStatus::Filled);
    assert_eq!(sell.account_id(), Some(reduced_account));
    assert_eq!(*link, Some(reduced.id));

    let [recovery, reduction] = reduced.events.as_slice() else {
        panic!("Expected one recovery and one reduce-only fill");
    };

    let report = &netting.broker(reduced_account).report;
    assert_eq!(recovery.last_qty, report.quantity);
    assert_eq!(reduction.trade_id, TradeId::from(REDUCE));
    assert_eq!(
        reduction.last_qty.as_decimal(),
        report.signed_decimal_qty - qty.as_decimal()
    );
    assert_eq!(reduction.order_side, OrderSide::Sell);
    assert_eq!(reduction.account_id, reduced_account);
}

#[when(
    regex = r"^a buy of (\d+) contract at ([0-9.]+) USD for (\S+) is projected onto its order before startup$"
)]
async fn recover_with_projected_order(
    world: &mut StartupWorld,
    qty: Quantity,
    price: Price,
    account: AccountId,
) {
    let mut node = build_startup_node(world, None, false);
    let node = &mut node.0;
    let (order, mut fill) = market_execution(
        node,
        world.instrument(),
        account,
        PROJECTED_OPEN,
        qty,
        price,
        false,
    );
    let order_id = order.client_order_id();
    let cache = node.kernel().cache();
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    fill.reconciliation = true;
    node.kernel()
        .exec_engine()
        .borrow_mut()
        .project_reconciliation_fill(&fill);

    {
        let cache = cache.borrow();
        let projected = cache.order(&order_id).unwrap();
        assert_eq!(projected.status(), OrderStatus::Filled);
        assert_eq!(projected.filled_qty(), qty);
        assert!(projected.position_id().is_some());
        assert_eq!(cache.positions_total_count(None, None, None, None, None), 0);
    }

    let result = start_and_stop_replay_node(node).await;
    cache.borrow_mut().clear_index();
    cache.borrow_mut().build_index();
    record_startup(world, node, result);
}

#[then(
    regex = r"^the projected order for (\S+) stays unbound after the index rebuild while (\S+) holds (\d+) contracts$"
)]
fn projected_order_stays_unbound(
    world: &mut StartupWorld,
    projected_account: AccountId,
    recovered_account: AccountId,
    qty: Quantity,
) {
    let netting = world.external_netting.as_ref().unwrap();
    let (order, link) = netting.order(ClientOrderId::from(PROJECTED_OPEN));
    assert_eq!(netting.positions.len(), 1);
    let recovered = netting.position(recovered_account);
    assert_eq!(recovered.quantity, qty);
    assert_eq!(order.account_id(), Some(projected_account));
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.trade_ids(), [&TradeId::from(PROJECTED_OPEN)]);
    assert!(order.position_id().is_some());
    assert_ne!(order.position_id(), Some(recovered.id));
    assert_eq!(*link, None);
}

#[when(
    regex = r"^the live node starts with a rejected correction for (\S+) and replays the same snapshot$"
)]
async fn retry_rejected_correction(world: &mut StartupWorld, account: AccountId) {
    let mut node = build_startup_node(world, None, false);
    let node = &mut node.0;
    let netting = world.external_netting.as_ref().unwrap();
    let broker = netting.broker(account);
    let mass_status = broker.mass_status();
    let foreign_account = netting
        .brokers
        .iter()
        .map(|broker| broker.report.account_id)
        .find(|other| *other != account)
        .unwrap();
    let cache = node.kernel().cache();
    let engine = node.kernel().exec_engine().clone();
    let mut manager = ExecutionManager::new(
        node.kernel().clock(),
        cache.clone(),
        ExecutionManagerConfig::default(),
    )
    .unwrap();
    let check = manager.prepare_position_report_check(UUID4::new(), &[]);
    let events = manager.reconcile_position_reports(
        &check,
        vec![broker.report.clone()],
        &IndexSet::new(),
        &IndexSet::new(),
    );

    let [
        accepted @ OrderEventAny::Accepted(_),
        rejected @ OrderEventAny::Filled(fill),
    ] = events.as_slice()
    else {
        panic!("Expected a synthetic acceptance and fill");
    };

    let order_id = accepted.client_order_id();
    let position_id = cache
        .borrow()
        .external_netting_position_id(world.instrument().id(), account)
        .unwrap();
    engine.borrow_mut().process(accepted);

    let foreign_open = OrderFilled {
        position_id: Some(position_id),
        account_id: foreign_account,
        client_order_id: ClientOrderId::from("O-FOREIGN-OPEN"),
        trade_id: TradeId::from("T-FOREIGN-OPEN"),
        ..fill.clone()
    };

    let mut occupied = Position::new(world.instrument(), foreign_open.clone());
    occupied.apply(&OrderFilled {
        order_side: OrderSide::Sell,
        client_order_id: ClientOrderId::from("O-FOREIGN-CLOSE"),
        trade_id: TradeId::from("T-FOREIGN-CLOSE"),
        ..foreign_open
    });

    cache
        .borrow_mut()
        .add_position(&occupied, OmsType::Netting)
        .unwrap();
    engine.borrow_mut().process(rejected);

    {
        let cache = cache.borrow();
        let order = cache.order(&order_id).unwrap();
        assert_eq!(order.status(), OrderStatus::Accepted);
        assert_eq!(order.filled_qty(), Quantity::zero(0));
        assert_eq!(cache.position_id(&order_id), None);
        assert_eq!(
            cache.position_ref(&position_id).unwrap().events,
            occupied.events
        );
    }

    cache
        .borrow_mut()
        .purge_position(position_id, false)
        .unwrap();
    assert!(cache.borrow().position_ref(&position_id).is_none());
    world.external_netting.as_mut().unwrap().rejected_order = Some(order_id);

    start_running(node).await;
    let replay = manager.reconcile_execution_mass_status(&mass_status, &engine);
    assert!(replay.unresolved_positions.is_empty());
    assert!(replay.events.is_empty());
    let result = node.stop().await;
    record_startup(world, node, result);
}

#[then(
    regex = r"^(\S+) has (\d+) contracts and the original synthetic order holds exactly one fill$"
)]
fn original_correction_filled_once(world: &mut StartupWorld, account: AccountId, qty: Quantity) {
    let netting = world.external_netting.as_ref().unwrap();
    let order_id = netting.rejected_order.unwrap();
    let (order, link) = netting.order(order_id);
    let position = netting.position(account);
    assert_eq!(netting.orders.len(), 1);
    assert_eq!(netting.positions.len(), 1);
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), qty);
    assert_eq!(order.account_id(), Some(account));
    assert_eq!(*link, Some(position.id));
    assert_eq!(position.quantity, qty);

    let [fill] = position.events.as_slice() else {
        panic!("Expected one fill after retry and replay");
    };

    assert_eq!(order.trade_ids(), [&fill.trade_id]);
    assert_eq!(fill.client_order_id, order_id);
    assert_eq!(fill.account_id, account);
    assert_eq!(fill.last_qty, qty);
    assert_eq!(
        fill.last_px.as_decimal(),
        netting.broker(account).report.avg_px_open.unwrap()
    );
}

fn legacy_position_id(instrument_id: InstrumentId) -> PositionId {
    PositionId::new(format!("{instrument_id}-EXTERNAL"))
}

async fn start_running(node: &mut LiveNode) {
    dst::time::timeout(Duration::from_secs(5), node.start())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(node.state(), NodeState::Running);
}

fn market_execution(
    node: &LiveNode,
    instrument: &InstrumentAny,
    account: AccountId,
    id: &str,
    qty: Quantity,
    price: Price,
    reduce_only: bool,
) -> (OrderAny, OrderFilled) {
    let (side, strategy_id) = if reduce_only {
        (OrderSide::Sell, StrategyId::from("REDUCE-001"))
    } else {
        (OrderSide::Buy, StrategyId::external())
    };

    let mut order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(node.kernel().trader_id())
        .strategy_id(strategy_id)
        .instrument_id(instrument.id())
        .client_order_id(id.into())
        .side(side)
        .quantity(qty)
        .reduce_only(reduce_only)
        .build();
    accept_order(&mut order, account, VenueOrderId::from(id));
    let fill = OrderFilledTestBuilder::new(&order, instrument)
        .trade_id(TradeId::from(id))
        .last_px(price)
        .without_position_id()
        .without_commission()
        .ts_event(node.kernel().clock().borrow().timestamp_ns())
        .build();
    (order, fill.into())
}
