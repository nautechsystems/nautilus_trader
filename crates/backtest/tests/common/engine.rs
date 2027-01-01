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
    any::Any,
    cell::{Cell, RefCell},
    rc::Rc,
};

use nautilus_common::{
    actor::{
        self, Actor, CallbackDispatchError, DataActor,
        registry::{DetachedCallback, reserve_actor_detached},
    },
    msgbus::{self, ShareableMessageHandler},
};
use nautilus_core::UnixNanos;
use nautilus_execution::models::fee::{FeeModelAny, MakerTakerFeeModel};
use nautilus_model::{
    data::Data,
    enums::{AccountType, BookType, OmsType, OrderSide, OrderType},
    events::OrderEventAny,
    identifiers::{StrategyId, Venue},
    instruments::{Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    orders::{OrderTestBuilder, stubs::OrderFilledTestBuilder},
    position::Position,
    types::{Money, Quantity},
};
use nautilus_trading::{Strategy, StrategyConfig, StrategyCore, nautilus_strategy};
use ustr::Ustr;

use super::{
    AccountAdjustmentOutcome, BacktestEngine, BacktestEngineConfig, ExchangeContext,
    SimulatedVenueConfig, SimulationModule, SimulationModuleResult,
};

pub(crate) const TURN_ACTOR_ID: &str = "TURN-ACTOR";
const TURN_FAILURE_TOPIC: &str = "turn.failure";

#[derive(Debug)]
pub(crate) struct TestStrategy {
    core: StrategyCore,
}

impl TestStrategy {
    pub(crate) fn new(config: StrategyConfig) -> Self {
        Self {
            core: StrategyCore::new(config),
        }
    }
}

impl DataActor for TestStrategy {
    fn on_stop(&mut self) -> anyhow::Result<()> {
        let _ = self.order().generate_client_order_id();
        Ok(())
    }
}

nautilus_strategy!(TestStrategy);

#[derive(Debug)]
pub(crate) struct TurnActor;

impl Actor for TurnActor {
    fn id(&self) -> Ustr {
        Ustr::from(TURN_ACTOR_ID)
    }

    fn handle(&mut self, _msg: &dyn Any) {}

    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub(crate) struct TurnCallback {
    observe: Option<Box<dyn FnOnce() -> String>>,
    trace: Rc<RefCell<Vec<String>>>,
}

impl DetachedCallback<TurnActor> for TurnCallback {
    type Invocation = Box<dyn FnOnce() -> String>;

    fn prepare(&mut self, _actor: &mut TurnActor, _current: bool) -> Option<Self::Invocation> {
        self.observe.take()
    }

    fn invoke(&mut self, observe: Self::Invocation, _is_current: impl Fn() -> bool) {
        self.trace.borrow_mut().push(observe());
    }
}

pub(crate) fn queue_turn_callback(
    trace: &Rc<RefCell<Vec<String>>>,
    observe: impl FnOnce() -> String + 'static,
) {
    reserve_actor_detached::<TurnActor, TurnCallback>(Ustr::from(TURN_ACTOR_ID), 0)
        .expect("callback admission")
        .commit(TurnCallback {
            observe: Some(Box::new(observe)),
            trace: trace.clone(),
        });
}

pub(crate) fn latch_publication_failure() {
    msgbus::subscribe_any(
        TURN_FAILURE_TOPIC.into(),
        ShareableMessageHandler::from_any(|_: &dyn Any| panic!("simulated subscriber failure")),
        None,
    );
    let result = std::panic::catch_unwind(|| msgbus::publish_any(TURN_FAILURE_TOPIC.into(), &0));

    assert!(result.is_err());
    assert_eq!(
        actor::callback_failure(),
        Some(CallbackDispatchError::PublicationUnwound)
    );
}

#[derive(Default)]
pub(crate) struct TestSimulationModule {
    pub(crate) fail_diagnostics: Cell<bool>,
    pub(crate) process_count: Rc<Cell<u32>>,
    pub(crate) callback_trace: Rc<RefCell<Vec<String>>>,
}

impl SimulationModule for TestSimulationModule {
    fn pre_process(&self, _data: &Data) -> anyhow::Result<()> {
        Ok(())
    }

    fn process(
        &self,
        _ts_now: UnixNanos,
        ctx: &ExchangeContext,
    ) -> anyhow::Result<SimulationModuleResult> {
        self.process_count.set(self.process_count.get() + 1);
        let venue = ctx.venue;
        queue_turn_callback(&self.callback_trace, move || venue.to_string());
        Ok(SimulationModuleResult::NotReady)
    }

    fn acknowledge(&self, _outcomes: &[AccountAdjustmentOutcome]) -> anyhow::Result<()> {
        Ok(())
    }

    fn log_diagnostics(&self) -> anyhow::Result<()> {
        if self.fail_diagnostics.replace(false) {
            anyhow::bail!("Diagnostics failed");
        }

        queue_turn_callback(&self.callback_trace, || "delivered".to_string());
        self.callback_trace
            .borrow_mut()
            .push("published".to_string());
        Ok(())
    }

    fn reset(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

pub(crate) fn create_engine_with_strategy(manage_stop: bool) -> (BacktestEngine, StrategyId) {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());

    let strategy_id = StrategyId::from(if manage_stop {
        "MANAGED-STOP-001"
    } else {
        "IMMEDIATE-STOP-001"
    });

    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(TestStrategy::new(StrategyConfig {
            strategy_id: Some(strategy_id),
            manage_stop,
            ..Default::default()
        }))
        .unwrap();

    if manage_stop {
        let order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(engine.trader_id())
            .strategy_id(strategy_id)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .build();
        let fill = OrderFilledTestBuilder::new(&order, &instrument).build();

        let OrderEventAny::Filled(fill) = fill else {
            unreachable!();
        };

        let position = Position::new(&instrument, fill);
        engine
            .kernel()
            .cache
            .borrow_mut()
            .add_position_without_order(&position, OmsType::Netting)
            .unwrap();
    }

    (engine, strategy_id)
}
