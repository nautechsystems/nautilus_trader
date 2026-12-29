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
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::Rc,
    sync::Arc,
};

use nautilus_common::{
    actor::{
        DataActor, DataActorNative, QueuedCallbackScope, drain_callbacks,
        registry::get_actor_unchecked,
    },
    cache::Cache,
    clock::{Clock, VirtualClock},
    component::Component,
    enums::{ComponentState, Environment},
    messages::execution::{CancelOrder, TradingCommand},
    msgbus::{
        self, MessageBus, MessagingSwitchboard, ShareableMessageHandler, TypedHandler,
        TypedIntoHandler, set_message_bus,
        stubs::{
            get_any_saving_handler, get_typed_into_message_saving_handler,
            get_typed_message_saving_handler,
        },
        switchboard::get_event_order_topic,
    },
    runner::{
        SyncTradingCommandSender, drain_trading_cmd_queue, replace_exec_cmd_sender,
        trading_cmd_queue_is_empty,
    },
    throttler::RateLimit,
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos};
use nautilus_execution::engine::{
    ExecutionEngine, config::ExecutionEngineConfig, stubs::StubExecutionClient,
};
use nautilus_model::{
    accounts::{AccountAny, MarginAccount},
    enums::{AccountType, OmsType, OrderSide, OrderStatus, OrderType, TimeInForce, TriggerType},
    events::{
        AccountState, OrderDenied, OrderEventAny, OrderSubmitted,
        order::spec::OrderCancelRejectedSpec,
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, StrategyId, TraderId,
        VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    orders::{
        Order, OrderAny, OrderTestBuilder,
        stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
    },
    stubs::TestDefault,
    types::{AccountBalance, Currency, Money, Price, Quantity},
};
use nautilus_portfolio::portfolio::Portfolio;
use nautilus_risk::engine::{RiskEngine, config::RiskEngineConfig};
use nautilus_system::{ClockFactory, trader::Trader};
use nautilus_testkit::cache::TestCacheDatabaseControl;
use nautilus_trading::{
    SplitAlgorithm, SplitAlgorithmConfig, Strategy, StrategyConfig, StrategyCore, nautilus_strategy,
};
use proptest::{
    prelude::{ProptestConfig, any, prop, prop_assert, prop_assert_eq, proptest},
    test_runner::RngSeed,
};
use rstest::rstest;

#[derive(Debug)]
struct TestStrategy {
    core: StrategyCore,
    denials: Vec<OrderDenied>,
    startup_order: Option<(OrderAny, ClientId)>,
    modify_on_submit: Option<(ClientOrderId, Price)>,
}

impl DataActor for TestStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        if let Some((order, client_id)) = self.startup_order.take() {
            self.submit_order(order, None, Some(client_id), None)?;
        }

        Ok(())
    }

    fn on_resume(&mut self) -> anyhow::Result<()> {
        DataActor::on_start(self)
    }
}

nautilus_strategy!(TestStrategy, {
    fn on_order_denied(&mut self, event: OrderDenied) {
        self.denials.push(event);
    }

    fn on_order_submitted(&mut self, _event: OrderSubmitted) {
        if let Some((id, price)) = self.modify_on_submit.take() {
            self.modify_order(id, None, Some(price), None, None, None)
                .unwrap();
        }
    }
});

struct SplitFixture {
    trader: Trader,
    cache: Rc<RefCell<Cache>>,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
}

impl SplitFixture {
    fn new(increment: u32, minimum: u32, maximum: Option<u32>) -> Self {
        let trader_id = TraderId::test_default();
        let instance_id = UUID4::new();
        let clock_factory = ClockFactory::test_default();
        set_message_bus(Rc::new(RefCell::new(MessageBus::new(
            trader_id,
            instance_id,
            None,
            None,
        ))));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock_factory.clock(),
            cache.clone(),
            None,
        )));

        let mut instrument = crypto_perpetual_ethusdt();
        instrument.size_precision = 2;
        instrument.size_increment = quantity(increment);
        instrument.min_quantity = Some(quantity(minimum));
        instrument.max_quantity = maximum.map(quantity);
        let instrument_id = instrument.id();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();

        let strategy_id = StrategyId::from("SplitTest-001");

        let mut trader = Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache.clone(),
            portfolio,
        );

        trader
            .add_exec_algorithm(SplitAlgorithm::new(SplitAlgorithmConfig::default()))
            .unwrap();
        trader
            .add_strategy(TestStrategy {
                denials: Vec::new(),
                startup_order: None,
                modify_on_submit: None,
                core: StrategyCore::new(StrategyConfig {
                    strategy_id: Some(strategy_id),
                    manage_gtd_expiry: true,
                    ..Default::default()
                }),
            })
            .unwrap();

        trader.start_components().unwrap();

        Self {
            trader,
            cache,
            strategy_id,
            instrument_id,
        }
    }

    fn external_engines(
        &self,
        external_client: ClientId,
        bypass_risk: bool,
    ) -> (Rc<RefCell<RiskEngine>>, ExecutionEngine) {
        self.engines_with_risk(
            external_client,
            RiskEngineConfig {
                bypass: bypass_risk,
                ..Default::default()
            },
        )
    }

    fn engines_with_risk(
        &self,
        external_client: ClientId,
        config: RiskEngineConfig,
    ) -> (Rc<RefCell<RiskEngine>>, ExecutionEngine) {
        let account = MarginAccount::new(
            AccountState::new(
                AccountId::from("BINANCE-001"),
                AccountType::Margin,
                vec![AccountBalance::new(
                    Money::from("1000000 USDT"),
                    Money::from("0 USDT"),
                    Money::from("1000000 USDT"),
                )],
                vec![],
                true,
                UUID4::new(),
                0.into(),
                0.into(),
                Some(Currency::USDT()),
            ),
            true,
        );

        self.cache
            .borrow_mut()
            .add_account(AccountAny::Margin(account))
            .unwrap();
        let clock = ClockFactory::test_default().clock();
        let portfolio = Portfolio::new(clock.clone(), self.cache.clone(), None);

        let execution_engine = ExecutionEngine::new(
            clock.clone(),
            self.cache.clone(),
            Some(ExecutionEngineConfig {
                external_clients: Some(vec![external_client]),
                ..Default::default()
            }),
        );

        let risk_engine = Rc::new(RefCell::new(RiskEngine::new(
            config,
            portfolio,
            clock,
            self.cache.clone(),
        )));

        RiskEngine::register_msgbus_handlers(&risk_engine);

        (risk_engine, execution_engine)
    }

    fn order_builder(&self, kind: OrderType, total: u32, cap: Option<u32>) -> OrderTestBuilder {
        let primary_id = ClientOrderId::from("O-SPLIT-PRIMARY");
        let mut builder = OrderTestBuilder::new(kind);
        builder
            .strategy_id(self.strategy_id)
            .instrument_id(self.instrument_id)
            .client_order_id(primary_id)
            .side(OrderSide::Buy)
            .quantity(quantity(total))
            .exec_algorithm_id(ExecAlgorithmId::from("SPLIT"))
            .exec_spawn_id(primary_id);

        if kind == OrderType::Limit {
            builder.price(Price::from("1900.00"));
        }

        if let Some(cap) = cap {
            builder.exec_algorithm_params(
                [("max_child_qty".into(), quantity(cap).to_string().into())].into(),
            );
        }

        builder
    }

    fn duplicate_child(&self, child_id: ClientOrderId) -> OrderAny {
        OrderTestBuilder::new(OrderType::Market)
            .strategy_id(self.strategy_id)
            .instrument_id(self.instrument_id)
            .client_order_id(child_id)
            .quantity(quantity(3_000))
            .build()
    }

    fn submit(&self, order: OrderAny, client_id: Option<ClientId>) -> anyhow::Result<()> {
        get_actor_unchecked::<TestStrategy>(&self.strategy_id.inner())
            .submit_order(order, None, client_id, None)
    }

    fn apply(&self, event: &OrderEventAny) {
        self.cache.borrow_mut().update_order(event).unwrap();
        let topic = get_event_order_topic(self.strategy_id);
        msgbus::publish_order_event(topic, event);
    }

    fn cancel(&self, client_order_id: ClientOrderId) {
        get_actor_unchecked::<TestStrategy>(&self.strategy_id.inner())
            .cancel_order(client_order_id, None, None)
            .unwrap();
    }
}

impl Drop for SplitFixture {
    fn drop(&mut self) {
        self.trader.stop_components().unwrap();
        self.trader.dispose_components().unwrap();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueuedAction {
    CancelDuringDispatch,
    CancelAfterDispatch,
    Resubmit,
    CancelBeforeRisk,
    CancelBeforeExecution,
}

#[rstest]
#[case(QueuedAction::Resubmit, false)]
#[case(QueuedAction::CancelBeforeRisk, false)]
#[case(QueuedAction::CancelBeforeRisk, true)]
#[case(QueuedAction::CancelBeforeExecution, false)]
#[case(QueuedAction::CancelBeforeExecution, true)]
#[case(QueuedAction::CancelDuringDispatch, false)]
#[case(QueuedAction::CancelDuringDispatch, true)]
#[case(QueuedAction::CancelAfterDispatch, false)]
#[case(QueuedAction::CancelAfterDispatch, true)]
fn test_split_queued_risk_reads_each_capped_slice(
    #[case] action: QueuedAction,
    #[case] cancel_child: bool,
    #[values(false, true)] queued_callbacks: bool,
    #[values(false, true)] bypass_risk: bool,
) {
    let fixture = SplitFixture::new(1, 1, Some(5_000));
    let _queued = queued_callbacks.then(QueuedCallbackScope::enter);
    replace_exec_cmd_sender(Arc::new(SyncTradingCommandSender));

    let external_client = ClientId::from("SPLIT-RECORDER");
    let (risk_engine, execution_engine) = fixture.external_engines(external_client, bypass_risk);
    let forwarded = Rc::new(RefCell::new(Vec::new()));
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::exec_engine_queue_execute(),
        TypedIntoHandler::from({
            let forwarded = forwarded.clone();
            move |command| forwarded.borrow_mut().push(command)
        }),
    );

    let order = fixture
        .order_builder(OrderType::Limit, 2_500, Some(1_000))
        .build();
    let primary_id = order.client_order_id();
    let child_id = ClientOrderId::from("O-SPLIT-PRIMARY-E1");
    let cancel_id = if cancel_child { child_id } else { primary_id };
    let strategy_id = fixture.strategy_id;
    let dispatched = Rc::new(RefCell::new(Vec::new()));
    let client_topic = format!("commands.trading.{external_client}");
    msgbus::subscribe_any(
        client_topic.into(),
        ShareableMessageHandler::from_typed({
            let dispatched = dispatched.clone();
            let cache = fixture.cache.clone();
            move |command: &TradingCommand| {
                let TradingCommand::SubmitOrder(command) = command else {
                    panic!("expected SubmitOrder");
                };

                if action == QueuedAction::CancelDuringDispatch
                    && command.client_order_id == cancel_id
                {
                    get_actor_unchecked::<TestStrategy>(&strategy_id.inner())
                        .cancel_order(cancel_id, None, None)
                        .unwrap();
                }

                let cache = cache.borrow();
                let order = cache.order(&command.client_order_id).unwrap();
                dispatched.borrow_mut().push((
                    command.client_order_id,
                    command.order_init.quantity,
                    order.quantity(),
                    order.status(),
                ));
            }
        }),
        None,
    );

    fixture
        .submit(order.clone(), Some(external_client))
        .unwrap();
    assert_eq!(risk_engine.borrow().command_count(), 0);
    assert!(forwarded.borrow().is_empty());

    match action {
        QueuedAction::CancelAfterDispatch
        | QueuedAction::CancelDuringDispatch
        | QueuedAction::CancelBeforeExecution => {}
        QueuedAction::Resubmit => {
            let duplicate = fixture.duplicate_child(child_id);
            for duplicate in [order, duplicate] {
                let id = duplicate.client_order_id();
                let error = fixture
                    .submit(duplicate, Some(external_client))
                    .unwrap_err();
                assert_eq!(error.to_string(), format!("Order denied: duplicate {id}"));
            }
        }
        QueuedAction::CancelBeforeRisk => {
            fixture.cancel(cancel_id);
            assert_eq!(
                fixture.cache.borrow().order(&cancel_id).unwrap().status(),
                OrderStatus::Canceled
            );
        }
    }

    drain_trading_cmd_queue();
    assert_eq!(drain_callbacks(32), Ok(false));

    assert!(trading_cmd_queue_is_empty());
    assert_eq!(risk_engine.borrow().command_count(), 3);
    assert!(dispatched.borrow().is_empty());

    let forwarded_count = if action == QueuedAction::CancelBeforeRisk {
        2
    } else {
        3
    };

    assert_eq!(forwarded.borrow().len(), forwarded_count);

    if action == QueuedAction::CancelBeforeExecution {
        fixture.cancel(cancel_id);
        assert_eq!(
            fixture.cache.borrow().order(&cancel_id).unwrap().status(),
            OrderStatus::Canceled
        );
    }

    for command in forwarded.take() {
        execution_engine.execute(command);
    }

    let canceled = matches!(
        action,
        QueuedAction::CancelBeforeRisk | QueuedAction::CancelBeforeExecution
    );
    let expected: Vec<_> = [
        (child_id, 1_000),
        (ClientOrderId::from("O-SPLIT-PRIMARY-E2"), 1_000),
        (primary_id, 500),
    ]
    .into_iter()
    .filter(|(id, _)| !canceled || *id != cancel_id)
    .map(|(id, size)| (id, quantity(size), quantity(size), OrderStatus::Initialized))
    .collect();

    assert_eq!(&*dispatched.borrow(), &expected);

    if action == QueuedAction::Resubmit {
        let duplicate = fixture.duplicate_child(child_id);
        let error = fixture.submit(duplicate, None).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Order denied: duplicate {child_id}")
        );
        let cache = fixture.cache.borrow();
        let child = cache.order(&child_id).unwrap();
        assert_eq!(child.quantity(), quantity(1_000));
        assert_eq!(child.exec_spawn_id(), Some(primary_id));
    }

    if action == QueuedAction::CancelAfterDispatch {
        fixture.cancel(cancel_id);
    }

    if matches!(
        action,
        QueuedAction::CancelAfterDispatch | QueuedAction::CancelDuringDispatch
    ) {
        let commands = forwarded.take();

        let [TradingCommand::CancelOrder(cancel)] = commands.as_slice() else {
            panic!("expected execution cancel, received {commands:?}");
        };

        assert_eq!(cancel.client_order_id, cancel_id);
        assert_eq!(cancel.client_id, Some(external_client));
        assert_eq!(
            fixture.cache.borrow().order(&cancel_id).unwrap().status(),
            OrderStatus::Initialized
        );
    }
}

#[rstest]
fn test_split_protects_child_during_initialization(#[values(false, true)] queued: bool) {
    let fixture = SplitFixture::new(1, 1, Some(1_000));
    let _queued = queued.then(QueuedCallbackScope::enter);
    let (handler, submissions) = get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::risk_engine_queue_execute(),
        handler,
    );
    let order = fixture.order_builder(OrderType::Limit, 1_500, None).build();
    let child_id = ClientOrderId::from("O-SPLIT-PRIMARY-E1");
    let strategy_id = fixture.strategy_id;
    let duplicate = fixture.duplicate_child(child_id);
    let attempted = Rc::new(Cell::new(false));
    msgbus::subscribe_order_events(
        get_event_order_topic(strategy_id).into(),
        TypedHandler::from({
            let attempted = attempted.clone();
            move |event: &OrderEventAny| {
                if matches!(event, OrderEventAny::Initialized(_))
                    && event.client_order_id() == child_id
                    && !attempted.replace(true)
                {
                    let error = get_actor_unchecked::<TestStrategy>(&strategy_id.inner())
                        .submit_order(duplicate.clone(), None, None, None)
                        .unwrap_err();
                    assert_eq!(
                        error.to_string(),
                        format!("Order denied: duplicate {child_id}")
                    );
                }
            }
        }),
        None,
    );

    fixture.submit(order.clone(), None).unwrap();
    assert_eq!(drain_callbacks(32), Ok(false));
    assert!(attempted.get());
    let cache = fixture.cache.borrow();
    let child = cache.order(&child_id).unwrap();
    assert_eq!(child.quantity(), quantity(1_000));
    assert_eq!(child.exec_spawn_id(), Some(order.client_order_id()));
    assert_eq!(
        cache.orders_for_exec_spawn(&order.client_order_id()).len(),
        2
    );
    assert_eq!(submissions.get_messages().len(), 2);
}

#[rstest]
fn test_split_protects_primary_during_reduction(
    #[values(1_500, 500)] remaining: u32,
    #[values(false, true)] modify: bool,
) {
    let fixture = SplitFixture::new(1, 1, Some(1_000));
    let (handler, submissions) = get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::risk_engine_queue_execute(),
        handler,
    );
    let order = fixture.order_builder(OrderType::Limit, 2_500, None).build();
    let primary_id = order.client_order_id();
    let strategy_id = fixture.strategy_id;
    let attempted = Rc::new(Cell::new(false));
    msgbus::subscribe_order_events(
        get_event_order_topic(strategy_id).into(),
        TypedHandler::from({
            let attempted = attempted.clone();
            let duplicate = order.clone();
            move |event: &OrderEventAny| {
                if let OrderEventAny::Updated(update) = event
                    && update.client_order_id == primary_id
                    && update.quantity == quantity(remaining)
                    && !attempted.replace(true)
                {
                    if modify {
                        get_actor_unchecked::<TestStrategy>(&strategy_id.inner())
                            .modify_order(primary_id, Some(quantity(2_000)), None, None, None, None)
                            .unwrap();
                    }

                    let error = get_actor_unchecked::<TestStrategy>(&strategy_id.inner())
                        .submit_order(duplicate.clone(), None, None, None)
                        .unwrap_err();
                    assert_eq!(
                        error.to_string(),
                        format!("Order denied: duplicate {primary_id}")
                    );
                }
            }
        }),
        None,
    );

    fixture.submit(order, None).unwrap();
    assert!(attempted.get());
    let submissions = submissions.get_messages();

    let sizes: Vec<_> = submissions
        .iter()
        .map(|command| {
            let TradingCommand::SubmitOrder(cmd) = command else {
                panic!("expected SubmitOrder")
            };

            cmd.order_init.quantity
        })
        .collect();

    let cache = fixture.cache.borrow();
    let primary = cache.order(&primary_id).unwrap();

    if modify {
        assert!(
            primary
                .events_ref()
                .iter()
                .any(|event| matches!(event, OrderEventAny::ModifyDenied(_)))
        );
        assert_eq!(sizes, vec![quantity(1_000); usize::from(remaining == 500)]);
        assert_eq!(primary.quantity(), quantity(remaining + 1_000));
        assert_eq!(primary.leaves_qty(), quantity(remaining + 1_000));
        assert_eq!(primary.status(), OrderStatus::Denied);
    } else {
        assert_eq!(sizes, [quantity(1_000), quantity(1_000), quantity(500)]);
        assert_eq!(primary.quantity(), quantity(500));
        assert_eq!(primary.leaves_qty(), quantity(500));
        assert_eq!(primary.status(), OrderStatus::Initialized);
    }
}

#[rstest]
fn test_split_preserves_persisted_reductions_at_handoff() {
    let fixture = SplitFixture::new(1, 1, Some(1_000));
    let (database, control) = TestCacheDatabaseControl::create();
    fixture.cache.borrow_mut().set_database(Box::new(database));
    let (handler, _submissions) = get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::risk_engine_queue_execute(),
        handler,
    );
    let order = fixture
        .order_builder(OrderType::Market, 2_500, None)
        .build();
    fixture.submit(order, None).unwrap();
    assert!(control.events().is_empty());
    assert_eq!(
        control.order_writes(),
        [
            "add_order:O-SPLIT-PRIMARY:25.00",
            "update_order:O-SPLIT-PRIMARY:15.00",
            "add_order:O-SPLIT-PRIMARY-E1:10.00",
            "update_order:O-SPLIT-PRIMARY:5.00",
            "add_order:O-SPLIT-PRIMARY-E2:10.00",
        ]
    );
}

#[rstest]
#[case("0.1", "0.01", "0.01", OrderStatus::Filled, "0.00")]
#[case("1.5", "2.25", "2.20", OrderStatus::PartiallyFilled, "0.05")]
#[case("1.5", "2.25", "2.25", OrderStatus::Filled, "0.00")]
fn test_split_replays_fitting_qty_after_fill(
    #[case] factor: &str,
    #[case] total: &str,
    #[case] fill_qty: &str,
    #[case] status: OrderStatus,
    #[case] leaves: &str,
) {
    let fixture = SplitFixture::new(1, 1, Some(300));
    let (handler, submissions) = get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::risk_engine_queue_execute(),
        handler,
    );
    let (handler, events) = get_typed_message_saving_handler(None);
    let topic = get_event_order_topic(fixture.strategy_id);
    msgbus::subscribe_order_events(topic.into(), handler, None);

    let order = fixture
        .order_builder(OrderType::Market, 225, None)
        .quantity(Quantity::from(factor) * Quantity::from(factor))
        .build();
    let id = order.client_order_id();
    fixture.submit(order, None).unwrap();
    assert_eq!(submissions.get_messages().len(), 1);
    let slice = fixture.cache.borrow().order_owned(&id).unwrap();
    let persisted = serde_json::to_vec(slice.events_ref()).unwrap();
    let recovered = OrderAny::from_events(serde_json::from_slice(&persisted).unwrap()).unwrap();
    assert_eq!(recovered.init_event().quantity.to_string(), total);
    assert_eq!(recovered.quantity().to_string(), total);
    let submitted = TestOrderEventStubs::submitted(&slice, AccountId::from("BINANCE-001"));
    fixture.apply(&submitted);

    let fill = {
        let cache = fixture.cache.borrow();
        let instrument = cache.instrument(&fixture.instrument_id).unwrap();
        let order = cache.order(&id).unwrap();
        OrderFilledTestBuilder::new(&order, instrument)
            .last_qty(Quantity::from(fill_qty))
            .build()
    };

    fixture.apply(&fill);

    let serialized = serde_json::to_vec(&events.get_messages()).unwrap();
    let events: Vec<OrderEventAny> = serde_json::from_slice(&serialized).unwrap();

    let OrderEventAny::Initialized(init) = &events[0] else {
        panic!("expected OrderInitialized");
    };

    assert_eq!(init.quantity.to_string(), total);
    let replayed = OrderAny::from_events(events).unwrap();
    assert_eq!(replayed.quantity().to_string(), total);
    assert_eq!(replayed.status(), status);
    assert_eq!(replayed.leaves_qty(), Quantity::from(leaves));
    assert_eq!(replayed.overfill_qty(), Quantity::zero(2));
}

#[rstest]
fn test_split_cancel_all_preserves_dispatched_slices(#[values(false, true)] queued: bool) {
    let fixture = SplitFixture::new(1, 1, Some(1_000));
    let _queued = queued.then(QueuedCallbackScope::enter);
    let clock = ClockFactory::test_default().clock();
    let mut engine = ExecutionEngine::new(clock, fixture.cache.clone(), None);
    let client_id = ClientId::from("SPLIT-STUB");
    let account_id = AccountId::from("BINANCE-001");

    let client = StubExecutionClient::new(
        client_id,
        account_id,
        fixture.instrument_id.venue,
        OmsType::Netting,
        None,
    );

    let cancels = client.cancel_all_commands();
    engine.register_client(Box::new(client)).unwrap();
    let (handler, commands) = get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::risk_engine_queue_execute(),
        handler.clone(),
    );
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::exec_engine_queue_execute(),
        handler,
    );
    let (handler, _emulator) = get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::order_emulator_execute(),
        handler,
    );
    let order = fixture.order_builder(OrderType::Limit, 1_500, None).build();
    let primary_id = order.client_order_id();
    let child_id = ClientOrderId::from("O-SPLIT-PRIMARY-E1");
    fixture.submit(order, Some(client_id)).unwrap();

    for command in commands.get_messages() {
        engine.execute(command);
    }

    commands.clear();
    let mut strategy = get_actor_unchecked::<TestStrategy>(&fixture.strategy_id.inner());
    strategy
        .cancel_all_orders(fixture.instrument_id, None, Some(client_id), false, None)
        .unwrap();
    drop(strategy);
    let [command] = commands.get_messages().try_into().unwrap();
    commands.clear();
    engine.execute(command);
    assert_eq!(drain_callbacks(32), Ok(false));
    assert_eq!(cancels.borrow().len(), 1);
    assert!(commands.get_messages().is_empty());

    for id in [child_id, primary_id] {
        let slice = fixture.cache.borrow().order_owned(&id).unwrap();
        assert!(fixture.cache.borrow().is_order_dispatched(&id));
        assert_eq!(slice.status(), OrderStatus::Initialized);
        let submitted = TestOrderEventStubs::submitted(&slice, account_id);
        fixture.apply(&submitted);
    }

    assert_eq!(drain_callbacks(32), Ok(false));
}

#[rstest]
#[case(None, false)]
#[case(Some("TWAP"), false)]
#[case(None, true)]
fn test_native_list_routes_by_first_algorithm(
    #[case] first_algo: Option<&str>,
    #[case] emulated: bool,
) {
    let fixture = SplitFixture::new(1, 1, Some(1_000));
    let (handler, risk) = get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::risk_engine_queue_execute(),
        handler,
    );
    let (handler, emulator) = get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::order_emulator_execute(),
        handler,
    );
    let (handler, algorithm) = get_any_saving_handler::<TradingCommand>(None);
    if let Some(first_algo) = first_algo {
        msgbus::register_any(format!("{first_algo}.execute").into(), handler);
    }

    let first_id = ClientOrderId::from("O-FIRST");
    let mut first = OrderTestBuilder::new(OrderType::Limit);
    first
        .strategy_id(fixture.strategy_id)
        .instrument_id(fixture.instrument_id)
        .client_order_id(first_id)
        .price(Price::from("1900.00"))
        .quantity(quantity(500));

    if let Some(id) = first_algo {
        first
            .exec_algorithm_id(ExecAlgorithmId::from(id))
            .exec_spawn_id(first_id);
    }

    if emulated {
        first.emulation_trigger(TriggerType::BidAsk);
    }

    let split = fixture.order_builder(OrderType::Limit, 1_500, None).build();
    let split_id = split.client_order_id();
    get_actor_unchecked::<TestStrategy>(&fixture.strategy_id.inner())
        .submit_order_list(vec![first.build(), split], None, None, None)
        .unwrap();

    let commands = if emulated {
        assert!(risk.get_messages().is_empty());
        assert!(algorithm.get_messages().is_empty());
        emulator.get_messages()
    } else if first_algo.is_some() {
        assert!(risk.get_messages().is_empty());
        assert!(emulator.get_messages().is_empty());
        algorithm.get_messages()
    } else {
        assert!(emulator.get_messages().is_empty());
        assert!(algorithm.get_messages().is_empty());
        risk.get_messages()
    };

    let [TradingCommand::SubmitOrderList(command)]: [TradingCommand; 1] =
        commands.try_into().unwrap()
    else {
        panic!("expected an order list");
    };

    assert_eq!(command.order_list.client_order_ids, [first_id, split_id]);
    assert_eq!(
        command.exec_algorithm_id,
        first_algo.map(ExecAlgorithmId::from)
    );
    assert_eq!(
        command.order_inits[1].exec_algorithm_id,
        Some(ExecAlgorithmId::from("SPLIT"))
    );
}

#[rstest]
fn test_split_modify_external_child(
    #[values(false, true)] accepted: bool,
    #[values(false, true)] explicit_client: bool,
) {
    let fixture = SplitFixture::new(1, 1, Some(1_000));
    let owner = ClientId::from("SPLIT-OWNER");
    let alternate = ClientId::from("SPLIT-ALTERNATE");

    let engine = ExecutionEngine::new(
        ClockFactory::test_default().clock(),
        fixture.cache.clone(),
        Some(ExecutionEngineConfig {
            external_clients: Some(vec![owner, alternate]),
            ..Default::default()
        }),
    );

    let (handler, risk) = get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::risk_engine_queue_execute(),
        handler,
    );
    let order = fixture.order_builder(OrderType::Limit, 1_500, None).build();
    let child_id = ClientOrderId::from("O-SPLIT-PRIMARY-E1");
    fixture.submit(order, Some(owner)).unwrap();

    for command in risk.get_messages() {
        engine.execute(command);
    }

    risk.clear();
    let venue_id = VenueOrderId::from("V-CHILD");

    if accepted {
        let account = AccountId::from("BINANCE-001");
        let child = fixture.cache.borrow().order_owned(&child_id).unwrap();
        fixture.apply(&TestOrderEventStubs::submitted(&child, account));
        let child = fixture.cache.borrow().order_owned(&child_id).unwrap();
        fixture.apply(&TestOrderEventStubs::accepted(&child, account, venue_id));
    }

    let client_id = explicit_client.then_some(alternate);
    let expected = client_id.unwrap_or(owner);
    let (handler, external) = get_any_saving_handler::<TradingCommand>(None);
    msgbus::subscribe_any(format!("commands.trading.{expected}").into(), handler, None);
    let price = Price::from("1898.50");
    get_actor_unchecked::<TestStrategy>(&fixture.strategy_id.inner())
        .modify_order(child_id, None, Some(price), None, client_id, None)
        .unwrap();

    let [TradingCommand::ModifyOrder(command)]: [TradingCommand; 1] =
        risk.get_messages().try_into().unwrap()
    else {
        panic!("expected a modification through risk");
    };

    assert_eq!(command.client_order_id, child_id);
    assert_eq!(command.client_id, Some(expected));
    assert_eq!(command.venue_order_id, accepted.then_some(venue_id));
    assert_eq!(command.price, Some(price));
    let command = TradingCommand::ModifyOrder(command);
    engine.execute(command.clone());
    assert_eq!(external.get_messages(), [command]);
    assert_eq!(fixture.cache.borrow().client_id(&child_id), Some(&owner));
}

#[rstest]
#[case::modify(false, false)]
#[case::cancel_then_modify(true, false)]
#[case::invalid_price(false, true)]
fn test_split_inline_external_modify_during_submit(
    #[case] cancel_first: bool,
    #[case] invalid_price: bool,
    #[values(false, true)] bypass_risk: bool,
) {
    let fixture = SplitFixture::new(1, 1, Some(1_000));
    let owner = ClientId::from("SPLIT-OWNER");
    let (risk, engine) = fixture.external_engines(owner, bypass_risk);
    let engine = Rc::new(RefCell::new(engine));
    ExecutionEngine::register_msgbus_handlers(&engine);

    let order = fixture.order_builder(OrderType::Limit, 1_500, None).build();
    let primary_id = order.client_order_id();
    let child_id = ClientOrderId::from("O-SPLIT-PRIMARY-E1");
    let strategy_id = fixture.strategy_id;
    let price = Price::from(if invalid_price { "1898.501" } else { "1898.50" });
    let topic = format!("commands.trading.{owner}");
    msgbus::subscribe_any(
        topic.as_str().into(),
        ShareableMessageHandler::from_typed(move |command: &TradingCommand| {
            if let TradingCommand::SubmitOrder(submit) = command
                && submit.client_order_id == child_id
            {
                let mut strategy = get_actor_unchecked::<TestStrategy>(&strategy_id.inner());
                if cancel_first {
                    strategy.cancel_order(child_id, None, None).unwrap();
                }

                strategy
                    .modify_order(child_id, None, Some(price), None, None, None)
                    .unwrap();
            }
        }),
        Some(10),
    );

    let (handler, external) = get_any_saving_handler::<TradingCommand>(None);
    msgbus::subscribe_any(topic.into(), handler, Some(0));
    let (handler, events) = get_typed_message_saving_handler(None);
    msgbus::subscribe_order_events(get_event_order_topic(strategy_id).into(), handler, None);

    fixture.submit(order, Some(owner)).unwrap();

    let commands = external.get_messages();

    let [
        TradingCommand::SubmitOrder(child),
        changes @ ..,
        TradingCommand::SubmitOrder(primary),
    ] = commands.as_slice()
    else {
        panic!("both submits must bracket the callback commands: {commands:?}");
    };

    assert_eq!(risk.borrow().command_count(), 3);
    assert_eq!(child.client_order_id, child_id);
    assert_eq!(primary.client_order_id, primary_id);

    let denials: Vec<_> = events
        .get_messages()
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::ModifyDenied(denied) => Some((denied.client_order_id, denied.reason)),
            _ => None,
        })
        .collect();

    if invalid_price && !bypass_risk {
        assert!(changes.is_empty());
        let reason = "PRICE_PRECISION_EXCEEDS_MAXIMUM: field=PRICE, price=1898.501, \
                      precision=3, max_precision=2";
        assert_eq!(denials, [(child_id, reason.into())]);
        return;
    }

    assert!(denials.is_empty());

    let [before @ .., TradingCommand::ModifyOrder(modify)] = changes else {
        panic!("expected the modification last");
    };

    assert_eq!(modify.client_order_id, child_id);
    assert_eq!(modify.client_id, Some(owner));
    assert_eq!(modify.price, Some(price));

    if cancel_first {
        let [TradingCommand::CancelOrder(cancel)] = before else {
            panic!("expected the cancel before the modification");
        };

        assert_eq!(cancel.client_order_id, child_id);
        assert_eq!(cancel.client_id, Some(owner));
    } else {
        assert!(before.is_empty());
    }
}

#[rstest]
fn test_split_modify_sibling_on_order_submitted(#[values(false, true)] queued: bool) {
    let fixture = SplitFixture::new(1, 1, Some(1_000));
    let owner = ClientId::from("SPLIT-OWNER");
    let (risk, engine) = fixture.external_engines(owner, false);
    let engine = Rc::new(RefCell::new(engine));
    ExecutionEngine::register_msgbus_handlers(&engine);
    let order = fixture.order_builder(OrderType::Limit, 1_500, None).build();
    let primary_id = order.client_order_id();
    let child_id = ClientOrderId::from("O-SPLIT-PRIMARY-E1");

    if queued {
        replace_exec_cmd_sender(Arc::new(SyncTradingCommandSender));
    }

    fixture.submit(order, Some(owner)).unwrap();

    if queued {
        drain_trading_cmd_queue();
    }

    let price = Price::from("1898.50");
    get_actor_unchecked::<TestStrategy>(&fixture.strategy_id.inner()).modify_on_submit =
        Some((child_id, price));
    let (handler, external) = get_any_saving_handler::<TradingCommand>(None);
    msgbus::subscribe_any(format!("commands.trading.{owner}").into(), handler, None);
    let primary = fixture.cache.borrow().order_owned(&primary_id).unwrap();
    let submitted = TestOrderEventStubs::submitted(&primary, AccountId::from("BINANCE-001"));
    msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), submitted);

    if queued {
        assert_eq!(risk.borrow().command_count(), 2);
        assert!(external.get_messages().is_empty());
        drain_trading_cmd_queue();
    }

    let [TradingCommand::ModifyOrder(modify)]: [TradingCommand; 1] =
        external.get_messages().try_into().unwrap()
    else {
        panic!("expected one sibling modification");
    };

    assert_eq!(risk.borrow().command_count(), 3);
    assert!(trading_cmd_queue_is_empty());
    assert_eq!(modify.client_order_id, child_id);
    assert_eq!(modify.client_id, Some(owner));
    assert_eq!(modify.price, Some(price));
}

#[rstest]
fn test_split_direct_cancel_forwards_dispatched_child_to_owner() {
    let fixture = SplitFixture::new(1, 1, Some(1_000));
    let (handler, submissions) = get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::risk_engine_queue_execute(),
        handler,
    );
    let (handler, cancels) = get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::exec_engine_queue_execute(),
        handler,
    );
    let client_id = ClientId::from("SPLIT-STUB");
    let order = fixture.order_builder(OrderType::Limit, 1_500, None).build();
    let child_id = ClientOrderId::from("O-SPLIT-PRIMARY-E1");
    fixture.submit(order, Some(client_id)).unwrap();
    assert_eq!(submissions.get_messages().len(), 2);
    fixture
        .cache
        .borrow_mut()
        .mark_orders_dispatched([child_id]);

    let mut command = CancelOrder::new(
        TraderId::test_default(),
        None,
        fixture.strategy_id,
        fixture.instrument_id,
        child_id,
        None,
        UUID4::new(),
        0.into(),
        None,
        None,
    );

    msgbus::send_any(
        "SPLIT.execute".into(),
        &TradingCommand::CancelOrder(command.clone()),
    );

    command.client_id = Some(client_id);
    assert_eq!(
        cancels.get_messages(),
        [TradingCommand::CancelOrder(command)]
    );
    assert_eq!(
        fixture.cache.borrow().order(&child_id).unwrap().status(),
        OrderStatus::Initialized
    );
}

#[rstest]
fn test_split_denied_gtd_has_no_timer(
    #[values(false, true)] list: bool,
    #[values(false, true)] queued: bool,
) {
    let fixture = SplitFixture::new(1, 1, Some(1_000));
    let _queued = queued.then(QueuedCallbackScope::enter);
    let mut strategy = get_actor_unchecked::<TestStrategy>(&fixture.strategy_id.inner());
    let clock = strategy.clock_rc();
    let deadline = clock.borrow().timestamp_ns() + DurationNanos::new(1_000_000);
    let order = fixture
        .order_builder(OrderType::Limit, 1_500, Some(0))
        .time_in_force(TimeInForce::Gtd)
        .expire_time(deadline)
        .build();
    let id = order.client_order_id();

    if list {
        strategy
            .submit_order_list(vec![order], None, None, None)
            .unwrap();
    } else {
        strategy.submit_order(order, None, None, None).unwrap();
    }

    assert_eq!(
        fixture.cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Denied
    );
    assert!(!strategy.has_gtd_expiry_timer(&id));
    drop(strategy);
    assert_eq!(drain_callbacks(32), Ok(false));
    assert_eq!(dispatch_component_time_events(&clock, deadline), 0);
}

#[rstest]
#[case::running(ComponentState::Running)]
#[case::start(ComponentState::Starting)]
#[case::resume(ComponentState::Resuming)]
fn test_split_managed_gtd_expires_children_after_primary_fill(
    #[case] submit_state: ComponentState,
    #[values(false, true)] queued: bool,
) {
    let fixture = SplitFixture::new(1, 1, Some(1_000));
    let _queued = queued.then(QueuedCallbackScope::enter);
    let (handler, submissions) = get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::risk_engine_queue_execute(),
        handler,
    );
    let (handler, cancellations) = get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::exec_engine_queue_execute(),
        handler,
    );
    let clock = get_actor_unchecked::<TestStrategy>(&fixture.strategy_id.inner()).clock_rc();
    let deadline = clock.borrow().timestamp_ns() + DurationNanos::new(1_000_000);
    let order = fixture
        .order_builder(OrderType::Limit, 2_500, None)
        .time_in_force(TimeInForce::Gtd)
        .expire_time(deadline)
        .build();
    let primary_id = order.client_order_id();
    let first = ClientOrderId::from("O-SPLIT-PRIMARY-E1");
    let second = ClientOrderId::from("O-SPLIT-PRIMARY-E2");
    let client_id = ClientId::from("SPLIT-RECORDER");
    if submit_state == ComponentState::Running {
        fixture.submit(order, Some(client_id)).unwrap();
    } else {
        let mut strategy = get_actor_unchecked::<TestStrategy>(&fixture.strategy_id.inner());
        Component::stop(&mut *strategy).unwrap();
        strategy.startup_order = Some((order, client_id));
        if submit_state == ComponentState::Resuming {
            Component::resume(&mut *strategy).unwrap();
        } else {
            Component::reset(&mut *strategy).unwrap();
            Component::start(&mut *strategy).unwrap();
        }
    }

    assert_eq!(submissions.get_messages().len(), 3);
    assert_eq!(drain_callbacks(32), Ok(false));

    {
        let mut strategy = get_actor_unchecked::<TestStrategy>(&fixture.strategy_id.inner());

        for id in [first, second, primary_id] {
            assert!(strategy.has_gtd_expiry_timer(&id));
        }
    }

    let account = AccountId::from("BINANCE-001");

    for id in [first, second, primary_id] {
        let slice = fixture.cache.borrow().order_owned(&id).unwrap();
        let submitted = TestOrderEventStubs::submitted(&slice, account);
        fixture.apply(&submitted);
        assert!(!fixture.cache.borrow().is_order_algorithm_handed_off(&id));
    }

    fixture.cancel(first);
    assert!(
        !get_actor_unchecked::<TestStrategy>(&fixture.strategy_id.inner())
            .has_gtd_expiry_timer(&first)
    );
    assert_eq!(cancellations.get_messages().len(), 1);
    cancellations.clear();
    let rejected = OrderEventAny::CancelRejected(
        OrderCancelRejectedSpec::builder()
            .trader_id(TraderId::test_default())
            .strategy_id(fixture.strategy_id)
            .instrument_id(fixture.instrument_id)
            .client_order_id(first)
            .account_id(account)
            .reason("Cancel rejected".into())
            .build(),
    );
    fixture.apply(&rejected);
    assert_eq!(drain_callbacks(32), Ok(false));
    assert!(
        get_actor_unchecked::<TestStrategy>(&fixture.strategy_id.inner())
            .has_gtd_expiry_timer(&first)
    );

    let fill = {
        let cache = fixture.cache.borrow();
        let primary = cache.order(&primary_id).unwrap();
        let instrument = cache.instrument(&fixture.instrument_id).unwrap();
        OrderFilledTestBuilder::new(&primary, instrument).build()
    };

    fixture.apply(&fill);
    assert_eq!(drain_callbacks(64), Ok(false));
    assert_eq!(
        fixture.cache.borrow().order(&primary_id).unwrap().status(),
        OrderStatus::Filled
    );
    assert_eq!(dispatch_component_time_events(&clock, deadline), 2);
    assert_eq!(drain_callbacks(32), Ok(false));

    let mut ids: Vec<_> = cancellations
        .get_messages()
        .into_iter()
        .map(|command| {
            let TradingCommand::CancelOrder(cancel) = command else {
                panic!("expected CancelOrder");
            };

            assert_eq!(cancel.client_id, Some(client_id));
            cancel.client_order_id
        })
        .collect();

    ids.sort();
    assert_eq!(ids, [first, second]);
}

#[rstest]
#[case::success(false, "3")]
#[case::exhausted(true, "3")]
#[case::timeout(false, "1")]
fn test_split_competing_submissions(
    #[values(false, true)] queued: bool,
    #[case] compete_again: bool,
    #[case] elapsed: &str,
) {
    let fixture = SplitFixture::new(1, 1, Some(1_000));
    let _queued = queued.then(QueuedCallbackScope::enter);
    let client = ClientId::from("SPLIT-RECORDER");

    let (risk, execution) = fixture.engines_with_risk(
        client,
        RiskEngineConfig {
            max_order_submit: RateLimit::new(1, DurationNanos::from_secs(1)),
            ..Default::default()
        },
    );

    let execution = Rc::new(RefCell::new(execution));
    ExecutionEngine::register_msgbus_handlers(&execution);
    let (handler, forwarded) = get_typed_into_message_saving_handler(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::exec_engine_queue_execute(),
        handler,
    );

    let compete = |name: &str| {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .strategy_id(fixture.strategy_id)
            .instrument_id(fixture.instrument_id)
            .client_order_id(ClientOrderId::new(name))
            .side(OrderSide::Buy)
            .quantity(quantity(500))
            .price(Price::from("1900.00"))
            .build();
        fixture.submit(order, Some(client)).unwrap();
        drain_trading_cmd_queue();
    };

    let primary = fixture
        .order_builder(OrderType::Limit, 1_500, None)
        .exec_algorithm_params(
            [
                ("min_interval_secs".into(), "1".into()),
                ("max_retries".into(), "1".into()),
                ("retry_delay_secs".into(), "1".into()),
                ("retry_max_elapsed_secs".into(), elapsed.into()),
            ]
            .into(),
        )
        .build();
    let id = primary.client_order_id();
    let clock = get_actor_unchecked::<SplitAlgorithm>(&"SPLIT".into()).clock_rc();
    let risk_clock = risk.borrow().clock().clone();
    let start = clock.borrow().timestamp_ns();
    let second = start + DurationNanos::from_secs(1);
    compete("O-COMPETE-1");
    fixture.submit(primary, Some(client)).unwrap();
    drain_trading_cmd_queue();
    assert_eq!(drain_callbacks(32), Ok(false));
    assert_eq!(forwarded.get_messages().len(), 1);
    assert_eq!(
        fixture.cache.borrow().order(&id).unwrap().quantity(),
        quantity(1_500)
    );
    risk_clock
        .borrow_mut()
        .as_any_mut()
        .downcast_mut::<VirtualClock>()
        .unwrap()
        .advance_time(second, true);

    if compete_again {
        compete("O-COMPETE-2");
    }

    assert_eq!(dispatch_component_time_events(&clock, second), 1);
    drain_trading_cmd_queue();
    assert_eq!(drain_callbacks(32), Ok(false));
    let retry_id = ClientOrderId::from("O-SPLIT-PRIMARY-E2");
    let timeout = elapsed == "1";
    let success = !compete_again && !timeout;
    if success {
        let child = fixture.cache.borrow().order_owned(&retry_id).unwrap();
        fixture.apply(&TestOrderEventStubs::submitted(
            &child,
            AccountId::from("BINANCE-001"),
        ));
        assert_eq!(drain_callbacks(32), Ok(false));
    }

    let third = second + DurationNanos::from_secs(1);
    risk_clock
        .borrow_mut()
        .as_any_mut()
        .downcast_mut::<VirtualClock>()
        .unwrap()
        .advance_time(third, true);
    assert_eq!(
        dispatch_component_time_events(&clock, third),
        usize::from(success)
    );
    drain_trading_cmd_queue();
    assert_eq!(drain_callbacks(32), Ok(false));
    let events = get_actor_unchecked::<TestStrategy>(&fixture.strategy_id.inner())
        .denials
        .clone();
    let mut actual: Vec<_> = events
        .iter()
        .map(|e| (e.client_order_id, e.reason.as_str()))
        .collect();
    actual.sort_unstable();
    let mut expected = vec![(
        ClientOrderId::from("O-SPLIT-PRIMARY-E1"),
        "RATE_LIMIT_EXCEEDED",
    )];

    if compete_again {
        expected.push((retry_id, "RATE_LIMIT_EXCEEDED"));
    }

    if !success {
        expected.push((id, "RATE_LIMIT_RETRY_EXHAUSTED"));
    }

    expected.sort_unstable();
    assert_eq!(actual, expected);

    let sent: Vec<_> = forwarded
        .get_messages()
        .iter()
        .map(|command| {
            let TradingCommand::SubmitOrder(cmd) = command else {
                panic!("expected submit")
            };

            (cmd.client_order_id, cmd.order_init.quantity)
        })
        .collect();

    let mut expected = vec![(ClientOrderId::from("O-COMPETE-1"), quantity(500))];
    if compete_again {
        expected.push((ClientOrderId::from("O-COMPETE-2"), quantity(500)));
    } else if success {
        expected.extend([(retry_id, quantity(1_000)), (id, quantity(500))]);
    }

    assert_eq!(sent, expected);
    assert_eq!(risk.borrow().command_count(), if timeout { 2 } else { 4 });
    assert_eq!(clock.borrow().timer_count(), 0);
}

fn dispatch_component_time_events(clock: &Rc<RefCell<dyn Clock>>, deadline: UnixNanos) -> usize {
    let handlers = {
        let mut clock = clock.borrow_mut();
        let clock = clock.as_any_mut().downcast_mut::<VirtualClock>().unwrap();
        let events = clock.advance_time(deadline, true);
        clock.match_handlers(events)
    };

    let count = handlers.len();

    for handler in handlers {
        handler.run();
    }

    count
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 768,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5_504c_4954),
        ..ProptestConfig::default()
    })]

    #[rstest]
    fn prop_split_retry_conserves_quantity(
        total in 101_u32..=700,
        denials in prop::collection::vec(any::<bool>(), 1..=16),
        queued in any::<bool>(),
    ) {
        let fixture = SplitFixture::new(1, 1, Some(100));
        let _queued = queued.then(QueuedCallbackScope::enter);
        let (handler, submissions) = get_typed_into_message_saving_handler(None);
        msgbus::register_trading_command_endpoint(MessagingSwitchboard::risk_engine_queue_execute(), handler);
        let clock = get_actor_unchecked::<SplitAlgorithm>(&"SPLIT".into()).clock_rc();
        let order = fixture.order_builder(OrderType::Limit, total, None)
            .exec_algorithm_params([
                ("max_retries".into(), "2".into()),
                ("retry_delay_secs".into(), "1".into()),
                ("retry_max_elapsed_secs".into(), "20".into()),
            ].into()).build();
        let id = order.client_order_id();
        fixture.submit(order, None).unwrap();
        let mut sent = 0;
        let mut retries = 0;
        let mut ids = HashSet::new();
        for (i, refuse) in denials.into_iter().chain(std::iter::repeat_n(false, 7)).enumerate() {
            assert_eq!(drain_callbacks(32), Ok(false));
            let messages = submissions.get_messages();
            prop_assert_eq!(messages.len(), i + 1);
            let TradingCommand::SubmitOrder(cmd) = &messages[i] else {panic!("expected submit")};
            let child_id = cmd.client_order_id;
            prop_assert!(ids.insert(child_id));
            let remaining = total - sent;
            prop_assert_eq!(cmd.order_init.quantity, quantity(remaining.min(100)));
            prop_assert_eq!(child_id == id, remaining <= 100);
            if child_id == id {
                break;
            }
            let now = clock.borrow().timestamp_ns();
            if refuse {
                let mut event = OrderDenied::new(cmd.trader_id, cmd.strategy_id, cmd.instrument_id,
                    child_id, "RATE_LIMIT_EXCEEDED".into(), UUID4::new(), now, now);
                event.causation_id = Some(cmd.command_id);
                fixture.apply(&OrderEventAny::Denied(event));
                retries += 1;
            } else {
                let child = fixture.cache.borrow().order_owned(&child_id).unwrap();
                fixture.apply(&TestOrderEventStubs::submitted(&child, AccountId::from("BINANCE-001")));
                retries = 0;
                sent += 100;
            }
            assert_eq!(drain_callbacks(32), Ok(false));
            let primary = fixture.cache.borrow().order_owned(&id).unwrap();
            prop_assert_eq!(primary.quantity(), quantity(total - sent));
            if retries > 2 {
                prop_assert_eq!(primary.status(), OrderStatus::Denied);
                prop_assert_eq!(primary.last_event().message().unwrap().as_str(), "RATE_LIMIT_RETRY_EXHAUSTED");
                break;
            }
            let delay = if refuse {1_000_000_000} else {1};
            prop_assert_eq!(dispatch_component_time_events(&clock, now + DurationNanos::new(delay)), 1);
        }
        prop_assert_eq!(clock.borrow().timer_count(), 0);
    }

    #[rstest]
    fn prop_split_dispatch_matches_partition_oracle(
        increment in prop::sample::select(vec![1_u32, 3, 5, 25, 50]),
        total_steps in 1_u32..=256,
        minimum_steps in 1_u32..=64,
        maximum_steps in proptest::option::weighted(0.85, 1_u32..=96),
        override_steps in proptest::option::weighted(0.75, 1_u32..=112),
        off_grid in proptest::bool::weighted(0.15),
        unaligned_min in any::<bool>(),
        unaligned_cap in any::<bool>(),
        limit in any::<bool>(),
    ) {
        let total = total_steps * increment + u32::from(off_grid && increment > 1);
        let min = minimum_steps * increment + u32::from(unaligned_min && increment > 1);
        let upper = |steps| steps * increment + u32::from(unaligned_cap && increment > 1);
        let max = maximum_steps.map(upper);
        let cap = override_steps.map(upper);
        let expected = max.into_iter().chain(cap).min().and_then(|upper| {
            minimum_slices(total, increment, min, upper)
        });

        let fixture = SplitFixture::new(increment, min, max);
        let submissions = Rc::new(RefCell::new(Vec::new()));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            TypedIntoHandler::from({
                let submissions = submissions.clone();
                move |command| {
                    let TradingCommand::SubmitOrder(command) = command else {
                        panic!("expected SubmitOrder");
                    };
                    submissions.borrow_mut().push(command);
                }
            }),
        );
        let kind = if limit { OrderType::Limit } else { OrderType::Market };
        let order = fixture.order_builder(kind, total, cap).build();
        let primary_id = order.client_order_id();
        fixture.submit(order, None).unwrap();

        let submissions = submissions.borrow();
        let cache = fixture.cache.borrow();
        let primary = cache.order(&primary_id).unwrap();
        let group = cache.orders_for_exec_spawn(&primary_id);
        if let Some(count) = expected {
            prop_assert_eq!(submissions.len(), count);
            prop_assert_eq!(group.len(), count);
            prop_assert_eq!(submissions.last().unwrap().client_order_id, primary_id);
            let mut ids = HashSet::with_capacity(count);
            let mut total_submitted = Quantity::zero(2);
            let cap = quantity(max.into_iter().chain(cap).min().unwrap());
            let min = quantity(min);
            let increment = quantity(increment);
            for command in &*submissions {
                let qty = command.order_init.quantity;
                prop_assert!(ids.insert(command.client_order_id));
                prop_assert_eq!(command.order_init.exec_spawn_id, Some(primary_id));
                prop_assert_eq!(command.order_init.order_type, kind);
                prop_assert_eq!(qty.precision, 2);
                prop_assert!(qty >= min && qty <= cap);
                prop_assert_eq!(qty.checked_floor_to_increment(increment), Some(qty));
                prop_assert_eq!(cache.order(&command.client_order_id).unwrap().quantity(), qty);
                total_submitted = total_submitted.checked_add(qty).unwrap();
            }
            prop_assert_eq!(total_submitted, quantity(total));
        } else {
            prop_assert!(submissions.is_empty());
            prop_assert_eq!(group.len(), 1);
            prop_assert_eq!(primary.status(), OrderStatus::Denied);
            prop_assert_eq!(primary.quantity(), quantity(total));
        }
    }
}

fn minimum_slices(total: u32, increment: u32, minimum: u32, maximum: u32) -> Option<usize> {
    if !total.is_multiple_of(increment) {
        return None;
    }

    // Enumerate reachable sums rather than repeating SPLIT's feasibility calculation
    let total = (total / increment) as usize;

    let valid_sizes = (1..=total).filter(|steps| {
        let size = u32::try_from(*steps).unwrap() * increment;
        (minimum..=maximum).contains(&size)
    });

    let mut counts = vec![None; total + 1];
    counts[0] = Some(0);

    for size in valid_sizes {
        for sum in size..=total {
            if let Some(previous) = counts[sum - size] {
                let count = previous + 1;
                counts[sum] = Some(counts[sum].map_or(count, |old: usize| old.min(count)));
            }
        }
    }

    counts[total]
}

fn quantity(cents: u32) -> Quantity {
    Quantity::from(format!("{}.{:02}", cents / 100, cents % 100).as_str())
}
