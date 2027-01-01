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
    cell::{Cell, RefCell},
    fmt::Debug,
    rc::{Rc, Weak},
    sync::Arc,
};

use indexmap::IndexMap;
use nautilus_analysis::{Returns, statistic::PortfolioStatistic};
use nautilus_backtest::{
    config::{BacktestEngineConfig, SimulatedVenueConfig},
    engine::BacktestEngine,
    modules::{
        AccountAdjustmentOutcome, ExchangeContext, SimulationModule, SimulationModuleHandle,
        SimulationModuleResult,
    },
};
use nautilus_common::{
    actor::{
        CallbackDispatchError, DataActor, DataActorCore,
        data_actor::DataActorConfig,
        registry::{ActorEntry, try_get_actor_unchecked},
    },
    cache::Cache,
    clock::{Clock, VirtualClock},
    component::{Component, component_state, register_component_actor, reset_component},
    enums::ComponentState,
    messages::{
        data::{DataCommand, UnsubscribeCommand},
        execution::SubmitOrder,
        system::ShutdownSystem,
    },
    msgbus::{
        self, MessagingSwitchboard,
        stubs::{TypedIntoMessageSavingHandler, get_typed_into_message_saving_handler},
        switchboard::get_event_order_topic,
    },
    nautilus_actor,
    runner::clear_command_queues,
    timer::{TimeEvent, TimeEventCallback},
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos};
use nautilus_execution::models::{
    fee::{FeeModelAny, MakerTakerFeeModel},
    fill::{DefaultFillModel, FillModel, FillModelAny, FillModelHandle},
    latency::{LatencyModelHandle, StaticLatencyModel},
};
#[cfg(feature = "defi")]
use nautilus_model::enums::CurrencyType;
use nautilus_model::{
    data::{Bar, BarSpecification, BarType, Data, FundingRateUpdate, QuoteTick},
    enums::{
        AccountType, AggregationSource, BarAggregation, BookType, ContingencyType, OmsType,
        OrderSide, OrderStatus, OrderType, PriceType, TimeInForce, TriggerType,
    },
    events::{OrderEventAny, OrderFilled, order::spec::OrderUpdatedSpec},
    identifiers::{
        AccountId, ActorId, ClientOrderId, ExecAlgorithmId, InstrumentId, OrderListId, PositionId,
        StrategyId, Venue, VenueOrderId,
    },
    instruments::{
        CryptoPerpetual, Instrument, InstrumentAny,
        stubs::{crypto_perpetual_ethusdt, default_fx_ccy},
    },
    orders::{
        Order, OrderAny, OrderTestBuilder,
        stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
    },
    position::Position,
    types::{Currency, Money, Price, Quantity},
};
use nautilus_portfolio::config::PortfolioConfig;
use nautilus_system::trader::Trader;
use nautilus_testkit::{cache::TestCacheDatabaseControl, components::StateActor};
use nautilus_trading::{
    ExecutionAlgorithm, ExecutionAlgorithmConfig, ExecutionAlgorithmCore, Strategy, StrategyConfig,
    StrategyCore, nautilus_execution_algorithm, nautilus_strategy, strategy::StrategyNative,
};
use rstest::rstest;
use rust_decimal::{Decimal, prelude::ToPrimitive};
#[cfg(feature = "defi")]
use rust_decimal_macros::dec;
use ustr::Ustr;

use super::*;

#[rstest]
fn test_add_actor_registers_actor_with_trader() {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let actor = EmptyActor::new();
    let actor_id = actor.actor_id();

    engine.add_actor(actor).unwrap();

    assert_eq!(engine.kernel().trader.borrow().actor_count(), 1);
    assert!(
        engine
            .kernel()
            .trader
            .borrow()
            .actor_ids()
            .contains(&actor_id)
    );
}

#[rstest]
fn test_add_exec_algorithm_registers_exec_algorithm_with_trader_and_endpoint() {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let exec_algorithm = EmptyExecutionAlgorithm::new();
    let exec_algorithm_id = exec_algorithm.id();
    let endpoint = format!("{exec_algorithm_id}.execute");

    engine.add_exec_algorithm(exec_algorithm).unwrap();

    assert_eq!(engine.kernel().trader.borrow().exec_algorithm_count(), 1);
    assert!(
        engine
            .kernel()
            .trader
            .borrow()
            .exec_algorithm_ids()
            .contains(&exec_algorithm_id)
    );
    assert!(msgbus::has_endpoint(&endpoint));
}

#[rstest]
fn test_add_exec_algorithm_while_running_returns_error() {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();

    engine
        .kernel_mut()
        .trader
        .borrow_mut()
        .initialize()
        .unwrap();
    engine.kernel_mut().trader.borrow_mut().start().unwrap();

    let result = engine.add_exec_algorithm(EmptyExecutionAlgorithm::new());
    assert!(result.is_err());
    assert_eq!(
        result.unwrap_err().to_string(),
        "Cannot add execution algorithms to running trader"
    );
    assert_eq!(engine.kernel().trader.borrow().exec_algorithm_count(), 0);
}

#[rstest]
fn test_add_actor_while_running_registers_actor_with_trader() {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let actor = EmptyActor::new();
    let actor_id = actor.actor_id();

    engine
        .kernel_mut()
        .trader
        .borrow_mut()
        .initialize()
        .unwrap();
    engine.kernel_mut().trader.borrow_mut().start().unwrap();

    engine.add_actor(actor).unwrap();

    assert_eq!(engine.kernel().trader.borrow().actor_count(), 1);
    assert!(
        engine
            .kernel()
            .trader
            .borrow()
            .actor_ids()
            .contains(&actor_id)
    );
}

#[rstest]
fn test_add_strategy_while_running_registers_strategy_and_market_exit_control() {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let strategy = EmptyStrategy::new();
    let strategy_id = StrategyId::new(strategy.actor_id().inner());
    let strategy_registry_id = strategy_id.inner();

    engine
        .kernel_mut()
        .trader
        .borrow_mut()
        .initialize()
        .unwrap();
    engine.kernel_mut().trader.borrow_mut().start().unwrap();

    engine.add_strategy(strategy).unwrap();

    assert_eq!(engine.kernel().trader.borrow().strategy_count(), 1);
    assert!(
        engine
            .kernel()
            .trader
            .borrow()
            .strategy_ids()
            .contains(&strategy_id)
    );
    assert_eq!(
        try_get_actor_unchecked::<EmptyStrategy>(&strategy_registry_id)
            .unwrap()
            .state(),
        ComponentState::Ready
    );

    engine
        .kernel()
        .trader
        .borrow()
        .start_strategy(&strategy_id)
        .unwrap();
    Trader::market_exit_strategy(&engine.kernel().trader, &strategy_id).unwrap();

    assert!(
        try_get_actor_unchecked::<EmptyStrategy>(&strategy_registry_id)
            .unwrap()
            .is_exiting()
    );
}

#[cfg(feature = "defi")]
#[rstest]
#[case(16, true)]
#[case(17, false)]
#[case(18, false)]
fn test_backtest_analysis_checks_engine_held_balance_precision(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] precision: u8,
    #[case] supported: bool,
    #[values(false, true)] streaming: bool,
) {
    let config = BacktestEngineConfig {
        bypass_logging: true,
        run_analysis: true,
        ..Default::default()
    };

    let mut engine = BacktestEngine::new(config).unwrap();

    let currency = Currency::new(
        "TST-ANALYSIS",
        precision,
        0,
        "Test balance",
        CurrencyType::Crypto,
    );

    let exact_amount = dec!(1000) + Decimal::new(1, u32::from(precision));
    let balance = Money::from_decimal(exact_amount, currency).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![balance])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    let quotes = vec![
        quote(id, "1000.00", "1001.00", 1),
        quote(id, "1000.00", "1001.00", 2),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    let run = engine.run(None, None, None, streaming);
    let completed = if streaming {
        run.unwrap();
        engine.end()
    } else {
        run
    };

    let result = engine.try_get_result();
    let portfolio = engine.kernel().portfolio();
    let analyzer = portfolio.try_analyzer();
    let exact_analyzer = portfolio.analyzer();

    if supported {
        completed.unwrap();
        assert_eq!(
            result.unwrap().stats_pnls[currency.code.as_str()]["PnL (total)"],
            0.0
        );
        assert_eq!(analyzer.unwrap().account_balances[&currency], balance);
    } else {
        let expected = format!(
            "Cannot analyze TST-ANALYSIS balance for BINANCE-001: Fixed-point precision {precision} exceeds maximum float precision 16"
        );
        assert_eq!(
            completed.unwrap_err().to_string(),
            format!(
                "Backtest completed, but portfolio analysis failed. Disable run_analysis to skip post-run analysis. {expected}"
            ),
        );
        assert_eq!(result.unwrap_err().to_string(), expected);
        assert_eq!(analyzer.unwrap_err().to_string(), expected);
    }

    assert_eq!(exact_analyzer.account_balances[&currency], balance);
    assert_eq!(exact_analyzer.account_balances_starting[&currency], balance);
    assert_eq!(engine.get_result().iterations, 2);
    assert!(engine.run_finished().is_some());
}

#[rstest]
fn test_add_strategies_stops_at_first_error() {
    // Batch should fail when the second strategy duplicates the first's ID,
    // and the first strategy must remain registered (fail-fast semantics).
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

    let s1 = EmptyStrategy::new();
    let s2 = EmptyStrategy::new(); // identical strategy_id
    let result = engine.add_strategies(vec![s1, s2]);
    assert!(result.is_err());
    assert_eq!(
        engine.kernel().trader.borrow().strategy_count(),
        1,
        "first strategy must remain registered after batch fail-fast",
    );
}

#[rstest]
fn test_get_result_includes_snapshot_position_history(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let strategy = SnapshotNettingFlip::new(instrument_id, Quantity::from("1.000"));
    engine.add_strategy(strategy).unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 3_000_000_000),
        quote(instrument_id, "998.00", "999.00", 4_000_000_000),
        quote(instrument_id, "998.00", "999.00", 5_000_000_000),
        quote(instrument_id, "997.00", "998.00", 6_000_000_000),
        quote(instrument_id, "997.00", "998.00", 7_000_000_000),
        quote(instrument_id, "999.00", "1000.00", 8_000_000_000),
        quote(instrument_id, "999.00", "1000.00", 9_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache_rc = engine.kernel().cache();

    let (
        expected_currency,
        mut expected_pnls,
        cached_positions_count,
        snapshots_realized,
        snapshot_positions_count,
    ) = {
        let cache = cache_rc.borrow();
        let positions = cache.positions(None, None, None, None, None);

        let mut expected_pnls: Vec<(PositionId, UnixNanos, Currency, f64)> = positions
            .iter()
            .filter_map(|p| {
                p.realized_pnl
                    .as_ref()
                    .map(|m| (p.id, p.ts_last, m.currency, m.as_f64()))
            })
            .collect();

        let snapshot_positions: Vec<Position> = positions
            .iter()
            .flat_map(|p| cache.position_snapshots(Some(&p.id), None))
            .collect();
        let snapshot_positions_count = snapshot_positions.len();
        expected_pnls.extend(snapshot_positions.iter().filter_map(|p| {
            p.realized_pnl
                .as_ref()
                .map(|m| (p.id, p.ts_last, m.currency, m.as_f64()))
        }));

        let snapshots_realized: f64 = snapshot_positions
            .iter()
            .filter_map(|p| p.realized_pnl.as_ref().map(|m| m.as_f64()))
            .sum();

        assert!(
            snapshot_positions_count > 0,
            "expected non-zero snapshot position count"
        );
        assert!(
            snapshots_realized.abs() > 0.0,
            "expected non-zero snapshot realized history"
        );

        let expected_currency = expected_pnls
            .first()
            .map(|(_, _, currency, _)| *currency)
            .expect("expected realized PnL history");

        let expected_pnls = expected_pnls
            .into_iter()
            .filter_map(|(position_id, ts_event, currency, pnl)| {
                (currency == expected_currency).then_some((position_id, ts_event, pnl))
            })
            .collect::<Vec<_>>();

        (
            expected_currency,
            expected_pnls,
            positions.len(),
            snapshots_realized,
            snapshot_positions_count,
        )
    };

    if let Some(recorded_pnls) = engine
        .kernel()
        .portfolio
        .borrow()
        .recorded_realized_pnls()
        .get(&expected_currency)
    {
        expected_pnls.retain(|(position_id, ts_event, _)| {
            let key = (canonical_position_id(*position_id), *ts_event);
            !recorded_pnls
                .iter()
                .any(|(recorded_position_id, recorded_ts_event, _)| {
                    (
                        canonical_position_id(*recorded_position_id),
                        *recorded_ts_event,
                    ) == key
                })
        });

        expected_pnls.extend(
            recorded_pnls
                .iter()
                .map(|(id, ts_event, pnl)| (*id, *ts_event, *pnl)),
        );
    }

    let expected_expectancy =
        expected_pnls.iter().map(|(_, _, pnl)| pnl).sum::<f64>() / expected_pnls.len() as f64;

    let bt_result = engine.get_result();
    assert_eq!(
        bt_result.summary["positions.snapshots"],
        snapshot_positions_count.to_string()
    );
    assert_eq!(
        bt_result.summary["positions.total_with_snapshots"],
        bt_result.total_positions.to_string()
    );
    assert_eq!(
        bt_result.summary["positions.total"],
        cached_positions_count.to_string()
    );
    assert_eq!(
        bt_result.total_positions,
        cached_positions_count + snapshot_positions_count
    );

    let expectancy = bt_result
        .stats_pnls
        .values()
        .find_map(|pnls| pnls.get("Expectancy").copied())
        .expect("Expectancy stat must exist");

    assert!(
        (expectancy - expected_expectancy).abs() < 1e-9,
        "expected Expectancy={expected_expectancy} to include snapshot history {snapshots_realized}, found {expectancy}"
    );
}

fn canonical_position_id(position_id: PositionId) -> PositionId {
    const UUID4_STRING_LEN: usize = 36;

    let value = position_id.as_str();

    let Some(separator_index) = value.len().checked_sub(UUID4_STRING_LEN + 1) else {
        return position_id;
    };

    if separator_index == 0 || value.as_bytes()[separator_index] != b'-' {
        return position_id;
    }

    let suffix = &value[separator_index + 1..];
    if suffix.parse::<UUID4>().is_ok() {
        PositionId::new(&value[..separator_index])
    } else {
        position_id
    }
}

#[rstest]
fn test_get_result_uses_recorded_account_currency_pnls(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_eur_base_margin_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let xrate_instrument = InstrumentAny::CurrencyPair(default_fx_ccy(
        Symbol::from("USDT/EUR"),
        Some(Venue::from("BINANCE")),
    ));
    let xrate_instrument_id = xrate_instrument.id();

    engine.add_instrument(&instrument).unwrap();
    engine.add_instrument(&xrate_instrument).unwrap();
    engine
        .add_strategy(SnapshotNettingFlip::new(
            instrument_id,
            Quantity::from("1.000"),
        ))
        .unwrap();

    let quotes = vec![
        quote_with_size(xrate_instrument_id, "0.90000", "0.90000", "1", 500_000_000),
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
        quote(instrument_id, "1010.00", "1011.00", 3_000_000_000),
        quote(instrument_id, "1010.00", "1011.00", 4_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let expected_eur_pnl = {
        let cache = engine.kernel().cache.borrow();
        let positions = cache.positions(None, Some(&instrument_id), None, None, None);

        let [position] = positions.as_slice() else {
            panic!("expected one cached position");
        };

        let realized_pnl = position
            .realized_pnl
            .as_ref()
            .expect("closed position should have realized PnL");

        assert!(position.is_closed());
        assert_eq!(realized_pnl.currency, Currency::USDT());

        (realized_pnl.as_decimal() * Decimal::new(9, 1))
            .round_dp(u32::from(Currency::EUR().precision))
    };

    let bt_result = engine.get_result();
    let eur_stats = bt_result
        .stats_pnls
        .get("EUR")
        .expect("EUR PnL stats must exist");
    let expectancy = eur_stats
        .get("Expectancy")
        .copied()
        .expect("Expectancy must use recorded EUR realized PnL");
    let expected = expected_eur_pnl
        .to_f64()
        .expect("expected EUR PnL should fit f64");

    assert!(
        (expectancy - expected).abs() < 1e-9,
        "expected EUR Expectancy={expected} from recorded account-currency PnL, found {expectancy}"
    );
}

struct ShutdownBeforeFutureTimer {
    core: StrategyCore,
    instrument_id: InstrumentId,
    shutdown_after: usize,
    tick_count: usize,
    timer_ts: u64,
    timer_count: std::rc::Rc<Cell<u32>>,
}

impl ShutdownBeforeFutureTimer {
    fn new(
        instrument_id: InstrumentId,
        shutdown_after: usize,
        timer_ts: u64,
        timer_count: std::rc::Rc<Cell<u32>>,
    ) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("SHUTDOWN-TIMER-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };

        Self {
            core: StrategyCore::new(config),
            instrument_id,
            shutdown_after,
            tick_count: 0,
            timer_ts,
            timer_count,
        }
    }
}

nautilus_strategy!(ShutdownBeforeFutureTimer, {
    fn on_market_exit(&mut self) {
        let timer_ts = self.timer_ts;
        self.clock()
            .set_time_alert_ns("exit_alert", timer_ts.into(), None, None)
            .unwrap();
    }
});

impl Debug for ShutdownBeforeFutureTimer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(ShutdownBeforeFutureTimer))
            .finish()
    }
}

impl DataActor for ShutdownBeforeFutureTimer {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        let timer_ts = self.timer_ts;
        self.clock()
            .set_time_alert_ns("future_timer", timer_ts.into(), None, None)?;
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        self.tick_count += 1;

        if self.tick_count == self.shutdown_after {
            self.shutdown_system(Some("shutdown before future timer".to_string()));
        }

        Ok(())
    }

    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
        if matches!(event.name.as_str(), "future_timer" | "exit_alert") {
            self.timer_count.set(self.timer_count.get() + 1);
        }

        Ok(())
    }
}

#[rstest]
fn test_non_streaming_shutdown_does_not_fire_future_timers(
    #[values(false, true)] managed: bool,
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    engine.add_actor(EmptyActor::new()).unwrap();
    let kernel_count = Rc::new(Cell::new(0));
    let fired = kernel_count.clone();
    let alert = TimeEventCallback::RustLocal(Rc::new(move |_| fired.set(fired.get() + 1)));
    engine
        .kernel()
        .clock
        .borrow_mut()
        .set_time_alert_ns("data_alert", 2_500_000_000.into(), Some(alert), None)
        .unwrap();
    let actor_count = Rc::new(Cell::new(0));
    let fired = actor_count.clone();
    let alert = TimeEventCallback::RustLocal(Rc::new(move |_| fired.set(fired.get() + 1)));
    engine.kernel().trader.borrow().get_component_clocks()[0]
        .borrow_mut()
        .set_time_alert_ns("actor_alert", 2_500_000_000.into(), Some(alert), None)
        .unwrap();

    let timer_count = std::rc::Rc::new(Cell::new(0));
    let mut strategy =
        ShutdownBeforeFutureTimer::new(instrument_id, 2, 2_500_000_000, timer_count.clone());
    strategy.core.config.manage_stop = managed;
    strategy.core.config.market_exit_interval_ms = 1_000;
    engine.add_strategy(strategy).unwrap();

    let batch = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1001.00", "1001.10", 2_000_000_000),
        quote(instrument_id, "1002.00", "1002.10", 3_000_000_000),
    ];
    engine.add_data(batch, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    assert_eq!(
        engine.get_result().iterations,
        2,
        "Run must stop on the shutdown tick",
    );
    assert_eq!(
        (timer_count.get(), actor_count.get(), kernel_count.get()),
        (0, 0, 0),
        "Future timer must not fire after shutdown in a non-streaming run",
    );
}

struct ShutdownFromTimer {
    core: StrategyCore,
    instrument_id: InstrumentId,
    shutdown_ts: u64,
    later_ts: u64,
    shutdown_fired: std::rc::Rc<Cell<u32>>,
    later_fired: std::rc::Rc<Cell<u32>>,
    quote_count: std::rc::Rc<Cell<u32>>,
}

impl ShutdownFromTimer {
    fn new(
        instrument_id: InstrumentId,
        shutdown_ts: u64,
        later_ts: u64,
        shutdown_fired: std::rc::Rc<Cell<u32>>,
        later_fired: std::rc::Rc<Cell<u32>>,
        quote_count: std::rc::Rc<Cell<u32>>,
    ) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("SHUTDOWN-FROM-TIMER-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };

        Self {
            core: StrategyCore::new(config),
            instrument_id,
            shutdown_ts,
            later_ts,
            shutdown_fired,
            later_fired,
            quote_count,
        }
    }
}

nautilus_strategy!(ShutdownFromTimer);

impl Debug for ShutdownFromTimer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(ShutdownFromTimer)).finish()
    }
}

impl DataActor for ShutdownFromTimer {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        let shutdown_ts = self.shutdown_ts;
        let later_ts = self.later_ts;
        self.clock()
            .set_time_alert_ns("shutdown_timer", shutdown_ts.into(), None, None)?;
        self.clock()
            .set_time_alert_ns("zz_later_timer", later_ts.into(), None, None)?;
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        self.quote_count.set(self.quote_count.get() + 1);
        Ok(())
    }

    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
        if event.name == "shutdown_timer" {
            self.shutdown_fired.set(self.shutdown_fired.get() + 1);
            self.shutdown_system(Some("shutdown from timer".to_string()));
        } else if event.name == "zz_later_timer" {
            self.later_fired.set(self.later_fired.get() + 1);
        }

        Ok(())
    }
}

struct ShutdownAndScheduleNewAlert {
    core: StrategyCore,
    instrument_id: InstrumentId,
    submit_ts: u64,
    new_alert_ts: u64,
    shutdown_fired: std::rc::Rc<Cell<u32>>,
    new_alert_fired: std::rc::Rc<Cell<u32>>,
}

impl ShutdownAndScheduleNewAlert {
    fn new(
        instrument_id: InstrumentId,
        submit_ts: u64,
        new_alert_ts: u64,
        shutdown_fired: std::rc::Rc<Cell<u32>>,
        new_alert_fired: std::rc::Rc<Cell<u32>>,
    ) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("SHUTDOWN-RESCHEDULE-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };

        Self {
            core: StrategyCore::new(config),
            instrument_id,
            submit_ts,
            new_alert_ts,
            shutdown_fired,
            new_alert_fired,
        }
    }
}

nautilus_strategy!(ShutdownAndScheduleNewAlert, {
    fn on_order_filled(&mut self, event: &OrderFilled) {
        self.clock()
            .set_time_alert_ns("shutdown_timer", event.ts_event, None, None)
            .expect("failed to schedule shutdown timer");
    }
});

impl Debug for ShutdownAndScheduleNewAlert {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(ShutdownAndScheduleNewAlert))
            .finish()
    }
}

impl DataActor for ShutdownAndScheduleNewAlert {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        let submit_ts = self.submit_ts;
        self.clock()
            .set_time_alert_ns("submit_timer", submit_ts.into(), None, None)?;
        Ok(())
    }

    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
        if event.name == "submit_timer" {
            let order = self
                .order()
                .market()
                .instrument_id(self.instrument_id)
                .order_side(OrderSide::Buy)
                .quantity(Quantity::from("1.000"))
                .call();
            self.submit_order(order, None, None, None)?;
        } else if event.name == "shutdown_timer" {
            self.shutdown_fired.set(self.shutdown_fired.get() + 1);
            let new_alert_ts = self.new_alert_ts;
            self.clock().set_time_alert_ns(
                "post_shutdown_alert",
                new_alert_ts.into(),
                None,
                None,
            )?;
            self.shutdown_system(Some("shutdown and reschedule".to_string()));
        } else if event.name == "post_shutdown_alert" {
            self.new_alert_fired.set(self.new_alert_fired.get() + 1);
        }

        Ok(())
    }
}

#[rstest]
fn test_shutdown_handler_scheduling_new_alert_does_not_fire_it(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    // Alerts scheduled by a shutdown handler must not fire on later flushes
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let shutdown_fired = std::rc::Rc::new(Cell::new(0));
    let new_alert_fired = std::rc::Rc::new(Cell::new(0));
    engine
        .add_strategy(ShutdownAndScheduleNewAlert::new(
            instrument_id,
            2_500_000_000,
            2_400_000_000,
            shutdown_fired.clone(),
            new_alert_fired.clone(),
        ))
        .unwrap();

    let batch = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1001.00", "1001.10", 2_000_000_000),
        quote(instrument_id, "1002.00", "1002.10", 3_000_000_000),
    ];
    engine.add_data(batch, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    assert_eq!(
        shutdown_fired.get(),
        1,
        "Shutdown timer must fire once before requesting shutdown",
    );
    assert_eq!(
        new_alert_fired.get(),
        0,
        "Alert scheduled by the shutdown handler must not fire after the stop",
    );
}

#[rstest]
fn test_shutdown_from_timer_during_flush_does_not_fire_later_timers(
    #[values(false, true)] managed: bool,
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    // A timer-triggered shutdown must drop later alerts queued for the same flush
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let shutdown_fired = std::rc::Rc::new(Cell::new(0));
    let later_fired = std::rc::Rc::new(Cell::new(0));
    let quote_count = std::rc::Rc::new(Cell::new(0));

    let mut strategy = ShutdownFromTimer::new(
        instrument_id,
        2_500_000_000,
        if managed {
            2_500_000_000
        } else {
            2_800_000_000
        },
        shutdown_fired.clone(),
        later_fired.clone(),
        quote_count.clone(),
    );

    strategy.core.config.manage_stop = managed;
    strategy.core.config.market_exit_interval_ms = 1_000;
    engine.add_strategy(strategy).unwrap();

    let mut batch = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1001.00", "1001.10", 2_000_000_000),
    ];

    if !managed {
        batch.push(quote(instrument_id, "1002.00", "1002.10", 3_000_000_000));
    }

    engine.add_data(batch, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    assert_eq!(
        shutdown_fired.get(),
        1,
        "Shutdown timer must fire once before requesting shutdown",
    );
    assert_eq!(
        later_fired.get(),
        0,
        "Later timer must not fire after a timer-initiated shutdown",
    );
    assert_eq!(
        quote_count.get(),
        2,
        "Quote arriving after a timer-initiated shutdown must not be delivered",
    );
    assert_eq!(
        engine.kernel().clock.borrow().timestamp_ns().as_u64(),
        if managed {
            3_000_000_000
        } else {
            2_500_000_000
        },
    );
}

#[rstest]
fn test_streaming_shutdown_finalizes_engine(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(ShutdownOnTick::new(instrument_id, 2))
        .unwrap();

    let batch = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1001.00", "1001.10", 2_000_000_000),
        quote(instrument_id, "1002.00", "1002.10", 3_000_000_000),
        quote(instrument_id, "1003.00", "1003.10", 4_000_000_000),
    ];
    engine.add_data(batch, None, true, true).unwrap();

    engine.run(None, None, None, true).unwrap();

    let result = engine.get_result();
    assert_eq!(
        result.iterations, 2,
        "Run must stop after the shutdown tick"
    );
    assert!(
        !engine.kernel().trader.borrow().is_running(),
        "Trader must be stopped after streaming shutdown finalization",
    );
}

#[rstest]
fn test_streaming_shutdown_on_last_tick_finalizes_engine(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    // Regression: shutdown published on the last quote leaves the loop via
    // streaming data-exhaustion rather than the top-of-loop force_stop check.
    // The finalize branch in run() must still observe the shutdown flag.
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(ShutdownOnTick::new(instrument_id, 3))
        .unwrap();

    let batch = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1001.00", "1001.10", 2_000_000_000),
        quote(instrument_id, "1002.00", "1002.10", 3_000_000_000),
    ];
    engine.add_data(batch, None, true, true).unwrap();

    engine.run(None, None, None, true).unwrap();

    assert!(
        !engine.kernel().trader.borrow().is_running(),
        "Trader must be stopped when shutdown fires on the last streaming tick",
    );
}

#[rstest]
fn test_reset_run_produces_same_results(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1001.00", "1001.10", 2_000_000_000),
        quote(instrument_id, "1002.00", "1002.10", 3_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    // First run
    engine.run(None, None, None, false).unwrap();
    let result1_iterations = engine.get_result().iterations;
    let result1_orders = engine.get_result().total_orders;
    let run_id = engine.run_id().unwrap();

    // Reset and run again with same data
    engine.reset().unwrap();
    assert_eq!(engine.run_id(), None);

    engine.run(None, None, None, false).unwrap();
    let result2_iterations = engine.get_result().iterations;
    let result2_orders = engine.get_result().total_orders;

    assert_eq!(result1_iterations, result2_iterations);
    assert_eq!(result1_orders, result2_orders);
    assert_eq!(result1_iterations, 3);
    assert_ne!(engine.run_id().unwrap(), run_id);
}

#[rstest]
fn test_list_venues() {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    assert!(engine.list_venues().is_empty());

    for (venue, balance) in [("BINANCE", "1_000_000 USDT"), ("BYBIT", "1_000_000 USD")] {
        engine
            .add_venue(
                SimulatedVenueConfig::builder()
                    .venue(Venue::from(venue))
                    .oms_type(OmsType::Netting)
                    .account_type(AccountType::Margin)
                    .book_type(BookType::L1_MBP)
                    .starting_balances(vec![Money::from(balance)])
                    .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                    .build()
                    .unwrap(),
            )
            .unwrap();
    }

    assert_eq!(
        engine.list_venues(),
        vec![Venue::from("BINANCE"), Venue::from("BYBIT")]
    );
}

#[rstest]
fn test_close_all_positions_in_on_stop_is_processed(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[values(false, true)] finalize_on_close: bool,
) {
    // Regression test for: closing orders emitted in on_stop() must be dispatched,
    // matched, and filled before the engine returns. Without the fix, the SubmitOrder
    // sits in the trading command queue and the position remains open at run end.
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let mut strategy = CloseOnStop::new(instrument_id, Quantity::from("1.000"));
    strategy.core.config.manage_stop = finalize_on_close;
    strategy.finalize_on_close = finalize_on_close;
    engine.add_strategy(strategy).unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 3_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();

    let open = cache.positions_open(None, Some(&instrument_id), None, None, None);
    assert!(
        open.is_empty(),
        "expected no open positions after on_stop close_all_positions, found {}",
        open.len(),
    );

    let closed = cache.positions_closed(None, Some(&instrument_id), None, None, None);
    assert_eq!(
        closed.len(),
        1,
        "expected one closed position after on_stop close_all_positions",
    );
    assert!(
        closed[0].is_closed(),
        "position must report is_closed() after run end",
    );

    assert_eq!(engine.backtest_end(), Some(3_000_000_000.into()));
    let bt_result = engine.get_result();
    assert_eq!(
        bt_result.total_orders, 2,
        "expected opening and closing orders to both be tracked",
    );
}

#[derive(Debug, Default)]
struct ProcessCallTracker {
    total_calls: Cell<u32>,
    last_ts: Cell<Option<UnixNanos>>,
    duplicate_ts_seen: Cell<bool>,
}

#[derive(Debug)]
struct CountingSimulationModule {
    tracker: std::rc::Rc<ProcessCallTracker>,
}

impl SimulationModule for CountingSimulationModule {
    fn pre_process(&self, _data: &Data) -> anyhow::Result<()> {
        Ok(())
    }

    fn process(
        &self,
        ts_now: UnixNanos,
        _ctx: &ExchangeContext,
    ) -> anyhow::Result<SimulationModuleResult> {
        let prev = self.tracker.last_ts.get();
        if prev == Some(ts_now) {
            self.tracker.duplicate_ts_seen.set(true);
        }

        self.tracker.last_ts.set(Some(ts_now));
        self.tracker
            .total_calls
            .set(self.tracker.total_calls.get() + 1);
        Ok(SimulationModuleResult::Completed(Vec::new()))
    }

    fn acknowledge(&self, _outcomes: &[AccountAdjustmentOutcome]) -> anyhow::Result<()> {
        Ok(())
    }

    fn log_diagnostics(&self) -> anyhow::Result<()> {
        Ok(())
    }

    fn reset(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
struct FailingDiagnosticsSimulationModule {
    fail_dispatch: bool,
}

impl SimulationModule for FailingDiagnosticsSimulationModule {
    fn pre_process(&self, _data: &Data) -> anyhow::Result<()> {
        Ok(())
    }

    fn process(
        &self,
        _ts_now: UnixNanos,
        _ctx: &ExchangeContext,
    ) -> anyhow::Result<SimulationModuleResult> {
        Ok(SimulationModuleResult::NotReady)
    }

    fn acknowledge(&self, _outcomes: &[AccountAdjustmentOutcome]) -> anyhow::Result<()> {
        Ok(())
    }

    fn log_diagnostics(&self) -> anyhow::Result<()> {
        if self.fail_dispatch {
            latch_publication_failure();
            Ok(())
        } else {
            anyhow::bail!("diagnostics failure")
        }
    }

    fn reset(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

#[rstest]
fn test_end_reports_simulation_module_diagnostics_error(
    #[values(false, true)] fail_dispatch: bool,
) {
    let config = BacktestEngineConfig::default();
    let mut engine = BacktestEngine::new(config).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("SIM"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USD")])
        .modules(vec![SimulationModuleHandle::new(
            FailingDiagnosticsSimulationModule { fail_dispatch },
        )])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();
    engine.run(None, None, None, true).unwrap();

    let error = engine.end().unwrap_err();

    if fail_dispatch {
        assert_eq!(
            error.downcast_ref::<CallbackDispatchError>(),
            Some(&CallbackDispatchError::PublicationUnwound)
        );
    } else {
        assert_eq!(
            error.to_string(),
            "Simulation module 0 log_diagnostics failed: diagnostics failure"
        );
    }

    assert!(engine.kernel().trader.borrow().is_stopped());
    assert!(engine.run_finished().is_some());
}

#[rstest]
fn test_end_does_not_double_run_modules_at_same_timestamp(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    // Regression guard: end() must not invoke run_venue_modules a second time at the
    // final timestamp after run_impl already ran them. SimulationModule::process is
    // documented as once-per-time-step; double-calling can double-apply Money
    // adjustments (FX rollover and user-defined modules).
    let tracker = std::rc::Rc::new(ProcessCallTracker::default());

    let module = CountingSimulationModule {
        tracker: tracker.clone(),
    };

    let config = BacktestEngineConfig::default();
    let mut engine = BacktestEngine::new(config).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .modules(vec![SimulationModuleHandle::new(module)])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    engine
        .add_strategy(CloseOnStop::new(instrument_id, Quantity::from("1.000")))
        .unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 3_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    assert!(
        !tracker.duplicate_ts_seen.get(),
        "SimulationModule::process invoked twice at the same timestamp; \
         end() must preserve the once-per-time-step contract",
    );
    assert!(
        tracker.total_calls.get() > 0,
        "expected the module to run at least once during the backtest",
    );
}

struct CancelOnStop {
    core: StrategyCore,
    instrument_id: InstrumentId,
    trade_size: Quantity,
    limit_price: Price,
    placed: bool,
}

impl CancelOnStop {
    fn new(instrument_id: InstrumentId, trade_size: Quantity, limit_price: Price) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("CANCEL-ON-STOP-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };

        Self {
            core: StrategyCore::new(config),
            instrument_id,
            trade_size,
            limit_price,
            placed: false,
        }
    }
}

nautilus_strategy!(CancelOnStop);

impl Debug for CancelOnStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(CancelOnStop)).finish()
    }
}

impl DataActor for CancelOnStop {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        self.cancel_all_orders(self.instrument_id, None, None, true, None)
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        if self.placed {
            return Ok(());
        }

        self.placed = true;
        let instrument_id = self.instrument_id;
        let trade_size = self.trade_size;
        let limit_price = self.limit_price;
        let order = self
            .order()
            .limit()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(trade_size)
            .price(limit_price)
            .call();
        self.submit_order(order, None, None, None)
    }
}

#[rstest]
fn test_cancel_all_orders_in_on_stop_is_processed(crypto_perpetual_ethusdt: CryptoPerpetual) {
    // Sibling regression to the close_all_positions case: cancel commands emitted in
    // on_stop must reach the venue and resolve before end() returns.
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    // Limit price well below market so the order rests rather than fills immediately.
    engine
        .add_strategy(CancelOnStop::new(
            instrument_id,
            Quantity::from("1.000"),
            Price::from("900.00"),
        ))
        .unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 3_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();

    let open = cache.orders_open(None, Some(&instrument_id), None, None, None);
    assert!(
        open.is_empty(),
        "expected no open orders after on_stop cancel_all_orders, found {}",
        open.len(),
    );

    let closed = cache.orders_closed(None, Some(&instrument_id), None, None, None);
    assert_eq!(
        closed.len(),
        1,
        "expected the limit order to be closed (canceled) after on_stop",
    );
    assert!(
        closed[0].is_canceled(),
        "expected the closed order to be in CANCELED status",
    );

    let bt_result = engine.get_result();
    assert_eq!(
        bt_result.total_orders, 1,
        "expected only the resting limit order to be tracked",
    );
}

#[rstest]
fn test_close_all_positions_in_on_stop_is_processed_streaming(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    // Streaming-mode counterpart: engine.run(streaming=true) does not call end()
    // internally; the BacktestNode-style caller invokes end() explicitly. The fix
    // must hold on this call path too, otherwise streaming consumers see the bug.
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    engine
        .add_strategy(CloseOnStop::new(instrument_id, Quantity::from("1.000")))
        .unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 3_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    engine.run(None, None, None, true).unwrap();
    engine.end().unwrap();

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();

    let open = cache.positions_open(None, Some(&instrument_id), None, None, None);
    assert!(
        open.is_empty(),
        "expected no open positions after streaming run + end(), found {}",
        open.len(),
    );

    let closed = cache.positions_closed(None, Some(&instrument_id), None, None, None);
    assert_eq!(
        closed.len(),
        1,
        "expected one closed position after streaming run + end()",
    );

    let bt_result = engine.get_result();
    assert_eq!(
        bt_result.total_orders, 2,
        "expected opening and closing orders in streaming mode",
    );
}

#[rstest]
fn test_streaming_end_settles_due_open_before_on_stop(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let target = crypto_perpetual_ethusdt;
    let target_id = target.id;
    let mut other = target.clone();
    other.id = InstrumentId::new(Symbol::from("BTCUSDT"), target_id.venue);
    other.raw_symbol = Symbol::from("BTCUSDT");
    let other_id = other.id;

    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(target_id.venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USDT")])
                .latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
                    DurationNanos::default(),
                    DurationNanos::new(1),
                    DurationNanos::default(),
                    DurationNanos::default(),
                )))
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(target))
        .unwrap();
    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(other))
        .unwrap();
    engine
        .add_strategy(CloseOnStop::new(target_id, Quantity::from("1.000")))
        .unwrap();
    engine
        .add_data(
            vec![
                quote(target_id, "1000.00", "1001.00", 1_000_000_000),
                quote(other_id, "5000.00", "5001.00", 2_000_000_000),
            ],
            None,
            true,
            true,
        )
        .unwrap();

    engine.run(None, None, None, true).unwrap();
    assert!(
        engine
            .kernel()
            .cache()
            .borrow()
            .positions_open(None, Some(&target_id), None, None, None)
            .is_empty()
    );

    engine.end().unwrap();

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();
    assert!(
        cache
            .positions_open(None, Some(&target_id), None, None, None)
            .is_empty()
    );
    let closed = cache.positions_closed(None, Some(&target_id), None, None, None);
    assert_eq!(closed.len(), 1);
    assert_eq!(engine.get_result().total_orders, 2);
}

#[rstest]
#[case::completed(1_500, 10_000, 4_000_000_000, 4_500_000_000)]
#[case::deadline(11_000, 10_000, 4_000_000_000, 13_000_000_000)]
#[case::in_flight(2_000, 250, 4_250_000_000, 4_250_000_000)]
fn test_managed_stop_with_delayed_close(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[values(false, true)] early_shutdown: bool,
    #[case] interval_ms: u64,
    #[case] grace_ms: u64,
    #[case] expected_close: u64,
    #[case] expected_end: u64,
) {
    let config = BacktestEngineConfig {
        delay_post_stop: std::time::Duration::from_millis(grace_ms),
        ..Default::default()
    };

    let (mut engine, instrument_id) = create_engine_with_latency(crypto_perpetual_ethusdt, config);
    let mut strategy = CloseOnStop::new(instrument_id, Quantity::from("1.000"));
    strategy.core.config.manage_stop = true;
    strategy.core.config.market_exit_interval_ms = interval_ms;
    engine.add_strategy(strategy).unwrap();

    if early_shutdown {
        let mut stop = ShutdownOnTick::new(instrument_id, 3);
        stop.core.change_order_id_tag("002").unwrap();
        engine.add_strategy(stop).unwrap();
    }

    let quotes = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(480),
            Some(3_500_000_000.into()),
            2_500_000_000.into(),
            2_500_000_000.into(),
        )),
        quote(instrument_id, "1000.00", "1001.00", 3_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();
    let result = engine.run(None, None, None, false);

    if interval_ms > grace_ms {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Failed to stop trader components: strategy CLOSE-ON-STOP-001 did not stop before the shutdown deadline"
        );
    } else {
        result.unwrap();
        engine.end().unwrap();
    }

    let cache = engine.kernel().cache.borrow();
    let closed = cache.positions_closed(None, Some(&instrument_id), None, None, None);
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].ts_closed, Some(expected_close.into()));
    assert!(closed[0].adjustments.is_empty());
    assert_eq!(engine.backtest_end(), Some(expected_end.into()));
}

#[rstest]
fn test_close_all_positions_in_on_stop_is_processed_with_latency(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    // Regression for issue #4062 follow-up: with a LatencyModel, the close orders
    // emitted in on_stop land in the venue's inflight queue with timestamps past
    // the final tick. The shutdown path must advance the clock to those arrival
    // timestamps so the commands settle before the engines stop.
    let (mut engine, instrument_id) =
        create_engine_with_latency(crypto_perpetual_ethusdt, BacktestEngineConfig::default());

    engine
        .add_strategy(CloseOnStop::new(instrument_id, Quantity::from("1.000")))
        .unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 3_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();

    let open = cache.positions_open(None, Some(&instrument_id), None, None, None);
    assert!(
        open.is_empty(),
        "expected no open positions after on_stop close with latency, found {}",
        open.len(),
    );

    let closed = cache.positions_closed(None, Some(&instrument_id), None, None, None);
    assert_eq!(
        closed.len(),
        1,
        "expected one closed position after on_stop close with latency",
    );

    let bt_result = engine.get_result();
    assert_eq!(
        bt_result.total_orders, 2,
        "expected opening and closing orders to both settle with latency",
    );
    // 1s base + 1s insert latency advances ts past the final 3s data tick
    assert_eq!(
        engine.backtest_end(),
        Some(UnixNanos::from(4_000_000_000)),
        "expected backtest_end to advance to the latency-deferred close arrival",
    );
}

struct OpenOnEveryQuote {
    core: StrategyCore,
    instrument_id: InstrumentId,
    trade_size: Quantity,
}

impl OpenOnEveryQuote {
    fn new(instrument_id: InstrumentId, trade_size: Quantity) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("OPEN-EVERY-QUOTE-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };

        Self {
            core: StrategyCore::new(config),
            instrument_id,
            trade_size,
        }
    }
}

nautilus_strategy!(OpenOnEveryQuote);

impl Debug for OpenOnEveryQuote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(OpenOnEveryQuote)).finish()
    }
}

impl DataActor for OpenOnEveryQuote {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        let instrument_id = self.instrument_id;
        let trade_size = self.trade_size;
        let order = self
            .order()
            .market()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(trade_size)
            .call();
        self.submit_order(order, None, None, None)
    }
}

struct OpenOnFirstBar {
    core: StrategyCore,
    instrument_id: InstrumentId,
    bar_type: BarType,
    settlement_timer: Option<UnixNanos>,
    submitted: bool,
}

impl OpenOnFirstBar {
    fn new(
        instrument_id: InstrumentId,
        bar_type: BarType,
        settlement_timer: Option<UnixNanos>,
    ) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("OPEN-FIRST-BAR-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };

        Self {
            core: StrategyCore::new(config),
            instrument_id,
            bar_type,
            settlement_timer,
            submitted: false,
        }
    }
}

nautilus_strategy!(OpenOnFirstBar);

impl Debug for OpenOnFirstBar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(OpenOnFirstBar)).finish()
    }
}

impl DataActor for OpenOnFirstBar {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_bars(self.bar_type, None, None);

        if let Some(settlement_timer) = self.settlement_timer {
            self.clock()
                .set_time_alert_ns("settlement", settlement_timer, None, None)?;
        }

        Ok(())
    }

    fn on_bar(&mut self, _bar: &Bar) -> anyhow::Result<()> {
        if self.submitted {
            return Ok(());
        }

        self.submitted = true;

        let order = self
            .order()
            .market()
            .instrument_id(self.instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .call();
        self.submit_order(order, None, None, None)
    }

    fn on_time_event(&mut self, _event: &TimeEvent) -> anyhow::Result<()> {
        Ok(())
    }
}

#[rstest]
#[case::single(None, None, "2001.00", 2_000_000_000, false)]
#[case::other_first(
    Some((true, 2_000_000_000)),
    None,
    "2001.00",
    2_000_000_000,
    false
)]
#[case::target_first(
    Some((false, 2_000_000_000)),
    None,
    "2001.00",
    2_000_000_000,
    false
)]
#[case::other_between_target_bars(
    Some((true, 1_500_000_000)),
    None,
    "2001.00",
    2_000_000_000,
    false
)]
#[case::timer_settlement(
    Some((false, 2_000_000_000)),
    Some(1_000_000_001),
    "1001.00",
    1_000_000_001,
    false
)]
#[case::streaming_chunks(
    Some((false, 1_500_000_000)),
    None,
    "2001.00",
    2_000_000_000,
    true
)]
fn test_latency_order_settles_on_instrument_data_or_timer(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] other_config: Option<(bool, u64)>,
    #[case] settlement_timer: Option<u64>,
    #[case] expected_price: &str,
    #[case] expected_ts: u64,
    #[case] streaming_chunks: bool,
) {
    let target = crypto_perpetual_ethusdt;
    let target_id = target.id;
    let mut other = target.clone();
    other.id = InstrumentId::new(Symbol::from("BTCUSDT"), target_id.venue);
    other.raw_symbol = Symbol::from("BTCUSDT");
    let other_id = other.id;

    let target_bar_type = BarType::new(
        target_id,
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
        AggregationSource::External,
    );

    let other_bar_type = BarType::new(
        other_id,
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
        AggregationSource::External,
    );

    let flat_bars = |bar_type, first, second, second_ts| {
        [(first, 1_000_000_000), (second, second_ts)]
            .into_iter()
            .map(|(price, ts)| {
                let price = Price::from(price);
                Data::Bar(Bar::new(
                    bar_type,
                    price,
                    price,
                    price,
                    price,
                    Quantity::from("10.000"),
                    UnixNanos::from(ts),
                    UnixNanos::from(ts),
                ))
            })
            .collect::<Vec<_>>()
    };

    let target_stream = (
        InstrumentAny::CryptoPerpetual(target),
        flat_bars(target_bar_type, "1001.00", "2001.00", 2_000_000_000),
    );

    let other_stream = (
        InstrumentAny::CryptoPerpetual(other),
        flat_bars(
            other_bar_type,
            "5001.00",
            "6001.00",
            other_config.map_or(2_000_000_000, |(_, second_ts)| second_ts),
        ),
    );

    let streams = match other_config {
        None => vec![target_stream],
        Some((true, _)) => vec![other_stream, target_stream],
        Some((false, _)) => vec![target_stream, other_stream],
    };

    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(target_id.venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USDT")])
                .latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
                    DurationNanos::default(),
                    DurationNanos::new(1),
                    DurationNanos::default(),
                    DurationNanos::default(),
                )))
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    if streaming_chunks {
        let mut streams = streams.into_iter();
        let (target_instrument, target_data) = streams.next().unwrap();
        let (other_instrument, other_data) = streams.next().unwrap();
        let mut target_data = target_data.into_iter();
        let target_first = target_data.next().unwrap();
        let target_second = target_data.next().unwrap();

        engine.add_instrument(&target_instrument).unwrap();
        engine.add_instrument(&other_instrument).unwrap();
        engine
            .add_strategy(OpenOnFirstBar::new(target_id, target_bar_type, None))
            .unwrap();
        engine
            .add_data(vec![target_first], None, true, true)
            .unwrap();
        engine.add_data(other_data, None, true, true).unwrap();

        engine.run(None, None, None, true).unwrap();
        assert!(
            engine
                .kernel()
                .cache()
                .borrow()
                .positions_open(None, Some(&target_id), None, None, None)
                .is_empty()
        );

        engine.clear_data();
        engine.run(None, None, None, true).unwrap();
        assert!(
            engine
                .kernel()
                .cache()
                .borrow()
                .positions_open(None, Some(&target_id), None, None, None)
                .is_empty()
        );

        engine
            .add_data(vec![target_second], None, true, true)
            .unwrap();
        engine.run(None, None, None, true).unwrap();
        engine.end().unwrap();
    } else {
        for (instrument, data) in streams {
            engine.add_instrument(&instrument).unwrap();
            engine.add_data(data, None, true, true).unwrap();
        }

        engine
            .add_strategy(OpenOnFirstBar::new(
                target_id,
                target_bar_type,
                settlement_timer.map(UnixNanos::from),
            ))
            .unwrap();
        engine.run(None, None, None, false).unwrap();
    }

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();
    let positions = cache.positions_open(None, Some(&target_id), None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from("1.000"));
    assert_eq!(positions[0].events.len(), 1);
    assert_eq!(positions[0].events[0].last_px, Price::from(expected_price));
    assert_eq!(
        positions[0].events[0].ts_event,
        UnixNanos::from(expected_ts)
    );
}

#[rstest]
#[case::same_day(true, DurationNanos::from_hours(1), None, false, "3950.00")]
#[case::overnight(true, DurationNanos::from_hours(4), None, false, "3950.00")]
#[case::weekend(true, DurationNanos::from_mins(2941), None, false, "3950.00")]
#[case::equity_curve_disabled(false, DurationNanos::from_mins(2941), None, false, "3950.00")]
#[case::data_at_midnight(true, DurationNanos::from_hours(2), None, false, "3950.00")]
#[case::other_data_at_midnight(true, DurationNanos::from_mins(2941), None, true, "3950.00")]
#[case::strategy_timer_at_midnight(
    true,
    DurationNanos::from_mins(2941),
    Some(DurationNanos::from_hours(2)),
    false,
    "3904.00"
)]
#[case::strategy_timer_after_midnight(
    true,
    DurationNanos::from_mins(2941),
    Some(DurationNanos::from_hours(3)),
    false,
    "3904.00"
)]
#[case::strategy_timer_with_data(
    true,
    DurationNanos::from_hours(2),
    Some(DurationNanos::from_hours(2)),
    false,
    "3950.00"
)]
fn test_latency_order_settles_across_equity_curve_timers(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] equity_curve: bool,
    #[case] reopen_after: DurationNanos,
    #[case] settlement_after: Option<DurationNanos>,
    #[case] other_data_at_midnight: bool,
    #[case] expected_price: &str,
) {
    let instrument_id = crypto_perpetual_ethusdt.id;

    let bar_type = BarType::new(
        instrument_id,
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
        AggregationSource::External,
    );

    let friday = UnixNanos::from(1_673_042_400_000_000_000);
    let reopen = friday + reopen_after;
    let settlement_timer = settlement_after.map(|after| friday + after);

    let data = [(friday, "3904.00"), (reopen, "3950.00")]
        .into_iter()
        .map(|(timestamp, value)| {
            let price = Price::from(value);
            Data::Bar(Bar::new(
                bar_type,
                price,
                price,
                price,
                price,
                Quantity::from("100.000"),
                timestamp,
                timestamp,
            ))
        })
        .collect();

    let mut engine = BacktestEngine::new(BacktestEngineConfig {
        portfolio: Some(PortfolioConfig {
            equity_curve,
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();

    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(instrument_id.venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USDT")])
                .latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
                    DurationNanos::new(1_000_000),
                    DurationNanos::default(),
                    DurationNanos::default(),
                    DurationNanos::default(),
                )))
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    if other_data_at_midnight {
        let mut other = crypto_perpetual_ethusdt.clone();
        other.id = InstrumentId::new(Symbol::from("BTCUSDT"), instrument_id.venue);
        other.raw_symbol = Symbol::from("BTCUSDT");
        let other_id = other.id;
        engine
            .add_instrument(&InstrumentAny::CryptoPerpetual(other))
            .unwrap();
        let midnight = friday.floor(DurationNanos::from_days(1)) + DurationNanos::from_days(1);
        engine
            .add_data(
                vec![quote(other_id, "5000.00", "5001.00", midnight.as_u64())],
                None,
                true,
                true,
            )
            .unwrap();
    }

    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt))
        .unwrap();
    engine.add_data(data, None, true, true).unwrap();
    engine
        .add_strategy(OpenOnFirstBar::new(
            instrument_id,
            bar_type,
            settlement_timer,
        ))
        .unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();
    let positions = cache.positions_open(None, Some(&instrument_id), None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from("1.000"));
    assert_eq!(positions[0].events.len(), 1);
    assert_eq!(
        (
            positions[0].events[0].last_px,
            positions[0].events[0].ts_event,
        ),
        (
            Price::from(expected_price),
            settlement_timer.unwrap_or(reopen),
        ),
    );

    let snapshots = engine
        .kernel()
        .portfolio()
        .snapshots(&positions[0].account_id);
    let mut expected_snapshots = Vec::new();
    if equity_curve {
        expected_snapshots.push(friday);
        let day = DurationNanos::from_days(1);
        let mut midnight = friday.floor(day) + day;
        while midnight <= reopen {
            expected_snapshots.push(midnight);
            midnight += day;
        }

        expected_snapshots.push(reopen);
    }

    assert_eq!(
        snapshots
            .iter()
            .map(|snapshot| snapshot.ts_event)
            .collect::<Vec<_>>(),
        expected_snapshots,
    );
}

#[rstest]
#[case::without_snapshots(None, 3_000_000_000)]
#[case::with_snapshots(Some(500), 5_000_000_000)]
fn test_trailing_final_tick_order_settles_with_latency(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] snapshot_interval_ms: Option<u64>,
    #[case] final_quote_ts: u64,
) {
    // The shutdown advance also covers commands emitted on the final data tick
    // (not just on_stop). Without it, the order submitted at the last quote sits
    // inflight past ts_now and never fills, leaving the position one fill short.
    let config = BacktestEngineConfig {
        portfolio: Some(PortfolioConfig {
            snapshot_interval_ms,
            ..Default::default()
        }),
        ..Default::default()
    };

    let mut engine = BacktestEngine::new(config).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
            DurationNanos::from_secs(1),
            DurationNanos::default(),
            DurationNanos::default(),
            DurationNanos::default(),
        )))
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    engine
        .add_strategy(OpenOnEveryQuote::new(
            instrument_id,
            Quantity::from("1.000"),
        ))
        .unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
        quote(instrument_id, "2000.00", "2001.00", final_quote_ts),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();

    let open = cache.positions_open(None, Some(&instrument_id), None, None, None);
    assert_eq!(
        open.len(),
        1,
        "expected a single netting position to remain open",
    );
    assert_eq!(
        open[0].quantity,
        Quantity::from("3.000"),
        "expected all three quotes (including the trailing one) to fill",
    );
    let end_ns = UnixNanos::from(final_quote_ts) + DurationNanos::from_secs(1);
    assert_eq!(
        open[0]
            .events
            .iter()
            .map(|event| (event.last_px, event.ts_event))
            .collect::<Vec<_>>(),
        vec![
            (Price::from("1001.00"), UnixNanos::from(2_000_000_000)),
            (Price::from("2001.00"), UnixNanos::from(final_quote_ts)),
            (Price::from("2001.00"), end_ns),
        ],
    );

    if snapshot_interval_ms.is_some() {
        let snapshots = engine.kernel().portfolio().snapshots(&open[0].account_id);
        assert_eq!(
            snapshots
                .iter()
                .map(|snapshot| snapshot.ts_event)
                .collect::<Vec<_>>(),
            [
                1_000_000_000,
                2_500_000_000,
                3_000_000_000,
                3_500_000_000,
                4_000_000_000,
                4_500_000_000,
                5_000_000_000,
                6_000_000_000,
            ]
            .map(UnixNanos::from)
            .to_vec(),
        );
    }

    let bt_result = engine.get_result();
    assert_eq!(
        bt_result.total_orders, 3,
        "expected one order per quote tick",
    );
    assert_eq!(
        engine.backtest_end(),
        Some(end_ns),
        "expected backtest_end to advance to the trailing inflight arrival",
    );
}

#[rstest]
fn test_cancel_all_orders_in_on_stop_is_processed_with_latency(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    // Sibling of the close-with-latency regression: cancels emitted in on_stop
    // route through get_delete_latency() rather than get_insert_latency(), so
    // the shutdown advance must cover the delete path too.
    let config = BacktestEngineConfig::default();
    let mut engine = BacktestEngine::new(config).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
            DurationNanos::default(),
            DurationNanos::default(),
            DurationNanos::default(),
            DurationNanos::from_millis(1_500),
        )))
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    engine
        .add_strategy(CancelOnStop::new(
            instrument_id,
            Quantity::from("1.000"),
            Price::from("900.00"),
        ))
        .unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 3_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();

    let open = cache.orders_open(None, Some(&instrument_id), None, None, None);
    assert!(
        open.is_empty(),
        "expected no open orders after on_stop cancel with latency, found {}",
        open.len(),
    );

    let closed = cache.orders_closed(None, Some(&instrument_id), None, None, None);
    assert_eq!(
        closed.len(),
        1,
        "expected the limit order to be closed after on_stop cancel",
    );
    assert!(
        closed[0].is_canceled(),
        "expected the closed order to be in CANCELED status",
    );
    assert_eq!(
        engine.backtest_end(),
        Some(UnixNanos::from(4_500_000_000)),
        "expected backtest_end to advance by the delete latency past the final tick",
    );
}

struct MultiInstrumentCloseOnStop {
    core: StrategyCore,
    instrument_ids: Vec<InstrumentId>,
    trade_size: Quantity,
    opened: Vec<bool>,
}

impl MultiInstrumentCloseOnStop {
    fn new(instrument_ids: Vec<InstrumentId>, trade_size: Quantity) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("MULTI-CLOSE-ON-STOP-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };

        let opened = vec![false; instrument_ids.len()];

        Self {
            core: StrategyCore::new(config),
            instrument_ids,
            trade_size,
            opened,
        }
    }
}

nautilus_strategy!(MultiInstrumentCloseOnStop);

impl Debug for MultiInstrumentCloseOnStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(MultiInstrumentCloseOnStop))
            .finish()
    }
}

impl DataActor for MultiInstrumentCloseOnStop {
    fn on_start(&mut self) -> anyhow::Result<()> {
        for instrument_id in self.instrument_ids.clone() {
            self.subscribe_quotes(instrument_id, None, None);
        }

        Ok(())
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        for instrument_id in self.instrument_ids.clone() {
            self.close_all_positions(instrument_id, None, None, None, None, None, None, None)?;
        }

        Ok(())
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        let Some(idx) = self
            .instrument_ids
            .iter()
            .position(|id| *id == quote.instrument_id)
        else {
            return Ok(());
        };

        if self.opened[idx] {
            return Ok(());
        }

        self.opened[idx] = true;
        let trade_size = self.trade_size;
        let order = self
            .order()
            .market()
            .instrument_id(quote.instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(trade_size)
            .call();
        self.submit_order(order, None, None, None)
    }
}

#[rstest]
fn test_close_all_positions_on_stop_multi_venue_latency_aggregates(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    // The engine-level max across venues must pick the global maximum inflight
    // arrival, otherwise a venue with the higher latency would be left with its
    // on_stop close still deferred when the engines stop.
    let perp_a = crypto_perpetual_ethusdt;
    let perp_b = perpetual_with_venue(&perp_a, Venue::from("OKX"));

    let config = BacktestEngineConfig::default();
    let mut engine = BacktestEngine::new(config).unwrap();

    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(Venue::from("BINANCE"))
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USDT")])
                .latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
                    DurationNanos::from_secs(2),
                    DurationNanos::default(),
                    DurationNanos::default(),
                    DurationNanos::default(),
                )))
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(Venue::from("OKX"))
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USDT")])
                .latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
                    DurationNanos::from_secs(1),
                    DurationNanos::default(),
                    DurationNanos::default(),
                    DurationNanos::default(),
                )))
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let instrument_a = InstrumentAny::CryptoPerpetual(perp_a);
    let instrument_b = InstrumentAny::CryptoPerpetual(perp_b);
    let id_a = instrument_a.id();
    let id_b = instrument_b.id();
    engine.add_instrument(&instrument_a).unwrap();
    engine.add_instrument(&instrument_b).unwrap();

    engine
        .add_strategy(MultiInstrumentCloseOnStop::new(
            vec![id_a, id_b],
            Quantity::from("1.000"),
        ))
        .unwrap();

    let quotes = vec![
        quote(id_a, "1000.00", "1001.00", 1_000_000_000),
        quote(id_b, "1000.00", "1001.00", 1_000_000_000),
        quote(id_a, "1000.00", "1001.00", 2_000_000_000),
        quote(id_b, "1000.00", "1001.00", 2_000_000_000),
        quote(id_a, "1000.00", "1001.00", 3_000_000_000),
        quote(id_b, "1000.00", "1001.00", 3_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();
    for id in [id_a, id_b] {
        let open = cache.positions_open(None, Some(&id), None, None, None);
        assert!(
            open.is_empty(),
            "expected no open positions on {id} after multi-venue on_stop close, found {}",
            open.len(),
        );
        let closed = cache.positions_closed(None, Some(&id), None, None, None);
        assert_eq!(
            closed.len(),
            1,
            "expected one closed position on {id} after multi-venue on_stop close",
        );
    }

    // 2s BINANCE latency wins over OKX's 1s, so the global max advance lands at 5s
    assert_eq!(
        engine.backtest_end(),
        Some(UnixNanos::from(5_000_000_000)),
        "expected backtest_end to advance to the slowest venue's inflight arrival",
    );
}

#[cfg(feature = "streaming")]
#[rstest]
fn test_end_returns_streaming_write_error() {
    use nautilus_common::msgbus::{self, switchboard};
    use nautilus_model::types::ERROR_PRICE;
    use nautilus_system::config::{RotationConfig, StreamingConfig};

    let directory = tempfile::tempdir().unwrap();
    let catalog_path = directory.path().to_string_lossy().into_owned();
    let instance_id = UUID4::new();

    let config = BacktestEngineConfig {
        instance_id: Some(instance_id),
        streaming: Some(StreamingConfig::new(
            catalog_path.clone(),
            None,
            1_000,
            false,
            RotationConfig::NoRotation,
        )),
        ..Default::default()
    };

    let mut engine = BacktestEngine::new(config).unwrap();

    // An error price cannot be encoded, so the writer records the failure for its close
    let instrument_id = InstrumentId::from("AUD/USD.SIM");

    let invalid = QuoteTick::new(
        instrument_id,
        ERROR_PRICE,
        ERROR_PRICE,
        Quantity::from("1"),
        Quantity::from("1"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );

    msgbus::publish_quote(switchboard::get_quotes_topic(instrument_id), &invalid);

    let error = engine.end().unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "Failed to close streaming writer at {catalog_path}/backtest/{instance_id}: Invalid \
             argument error: Metadata 'price_precision' is 255, maximum supported catalog scale \
             is 16"
        ),
    );
}

mod serial_tests {
    use super::*;

    #[rstest]
    fn test_reset_run_with_shutdown_on_error_replays_data(
        crypto_perpetual_ethusdt: CryptoPerpetual,
    ) {
        let config = BacktestEngineConfig {
            shutdown_on_error: true,
            ..Default::default()
        };

        let fee_model = FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into();
        let mut engine = create_engine_with_config(config, fee_model);
        let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
        let instrument_id = instrument.id();
        engine.add_instrument(&instrument).unwrap();
        let quotes = vec![
            quote(instrument_id, "2500.00", "2500.50", 5_000_000_000),
            quote(instrument_id, "2501.00", "2501.50", 6_000_000_000),
            quote(instrument_id, "2502.00", "2502.50", 7_000_000_000),
        ];
        engine.add_data(quotes, None, true, true).unwrap();
        engine.run(None, None, None, false).unwrap();
        let first_iterations = engine.get_result().iterations;
        engine.reset().unwrap();

        engine.run(None, None, None, false).unwrap();
        let second_iterations = engine.get_result().iterations;

        assert_eq!(first_iterations, 3);
        assert_eq!(second_iterations, 3);
        assert!(!engine.kernel().is_shutdown_requested());
    }
}

fn create_stop_market_order(instrument: &CryptoPerpetual) -> OrderAny {
    OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("5100.00"))
        .quantity(Quantity::from(1))
        .emulation_trigger(TriggerType::BidAsk)
        .build()
}

fn create_submit_order_command(order: &OrderAny) -> SubmitOrder {
    SubmitOrder::new(
        order.trader_id(),
        None,
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.init_event().clone(),
        order.exec_algorithm_id(),
        None,
        None,
        UUID4::new(),
        0.into(),
        None,
        None,
    )
}

fn register_data_command_handler(id: &str) -> TypedIntoMessageSavingHandler<DataCommand> {
    let (handler, saving_handler) =
        get_typed_into_message_saving_handler::<DataCommand>(Some(Ustr::from(id)));
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    saving_handler
}

#[rstest]
fn test_shutdown_reason_is_excluded_from_canonical_summary() {
    let engine = create_engine();
    let reason = "Traceback from /machine-specific/strategy.py";

    let command = ShutdownSystem::new(
        engine.trader_id(),
        "TestComponent".into(),
        Some(reason.to_string()),
        UUID4::new(),
        UnixNanos::from(1),
        None,
    );

    let topic = MessagingSwitchboard::shutdown_system_topic();
    msgbus::publish_any(topic, command.as_any());

    let result = engine.get_result();
    let canonical = engine.get_canonical_result().unwrap();
    assert_eq!(result.summary["shutdown.reason"], reason);
    assert_eq!(canonical.as_value()["summary"].get("shutdown.reason"), None);
}

#[rstest]
fn test_replay_observer_reads_processed_rows_across_reset(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let mut engine = create_engine_with_message_queue(&crypto_perpetual_ethusdt, false);
    let instrument_id = crypto_perpetual_ethusdt.id();
    let data_engine = Rc::clone(&engine.kernel().data_engine);
    let observed = Rc::new(RefCell::new(Vec::new()));
    let quotes = Rc::clone(&observed);

    engine.set_replay_observer(Some(Box::new(move || {
        let engine = data_engine.borrow();
        let quote = *engine.cache().borrow().quote(&instrument_id).unwrap();
        quotes.borrow_mut().push(quote);
    })));

    let expected = [
        (110_u64, "1000.00", "1001.00"),
        (110, "1002.00", "1003.00"),
        (120, "1004.00", "1005.00"),
    ]
    .map(|(time, bid, ask)| {
        QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from(ask),
            Quantity::from("1.000"),
            Quantity::from("2.000"),
            time.into(),
            time.into(),
        )
    });

    let data = expected.map(Data::Quote).into();
    engine.add_data(data, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();
    assert_eq!(observed.borrow().as_slice(), expected);

    engine.reset().unwrap();
    engine.run(None, None, None, false).unwrap();
    assert_eq!(observed.borrow().as_slice(), expected.repeat(2));

    engine.set_replay_observer(None);
    engine.reset().unwrap();
    engine.run(None, None, None, false).unwrap();
    assert_eq!(observed.borrow().as_slice(), expected.repeat(2));
}

#[rstest]
fn test_dispose_releases_replay_observer() {
    let mut engine = create_engine();
    let observations = Rc::new(Cell::new(0));
    let captured = Rc::clone(&observations);
    engine.set_replay_observer(Some(Box::new(move || captured.set(captured.get() + 1))));

    engine.dispose();

    assert_eq!(Rc::strong_count(&observations), 1);
}

#[rstest]
fn test_terminal_cleanup_stops_managed_strategy_and_actor(
    #[values(false, true)] deferred: bool,
    #[values(false, true)] reset: bool,
    #[values(false, true)] remove: bool,
) {
    let (mut engine, strategy_id) = create_engine_with_strategy(true);
    let actor_id = ActorId::from("EXIT-ACTOR");
    let (_, control) = TestCacheDatabaseControl::create();
    engine
        .add_actor(StateActor::new(actor_id, control.clone(), IndexMap::new()))
        .unwrap();
    engine
        .run(Some(0.into()), Some(1.into()), None, true)
        .unwrap();

    if deferred {
        engine.kernel_mut().stop_trader();
    }

    if remove {
        engine
            .kernel()
            .trader
            .borrow_mut()
            .remove_strategy(&strategy_id)
            .unwrap();
    }

    if deferred && remove {
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Stopped
        );
    }

    if reset {
        engine.reset().unwrap();
        assert_eq!(
            component_state(&actor_id.inner()).unwrap(),
            ComponentState::Ready
        );
    } else {
        engine.dispose();
        assert!(engine.kernel().trader.borrow().is_disposed());
        assert_eq!(engine.kernel().trader.borrow().component_count(), 0);
    }

    assert_eq!(control.events(), ["actor.on_start", "actor.on_stop"]);
}

#[rstest]
fn test_reset_after_managed_stop_timer_panic() {
    let (mut engine, strategy_id) = create_engine_with_strategy(true);
    engine
        .run(Some(0.into()), Some(1.into()), None, true)
        .unwrap();
    let clock = engine.kernel().trader.borrow().get_component_clocks()[0].clone();
    let timer = TimeEventCallback::RustLocal(Rc::new(|_| panic!("exit timer panic")));
    clock
        .borrow_mut()
        .set_time_alert_ns("panic", 2.into(), Some(timer), None)
        .unwrap();

    let panic =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.end())).unwrap_err();
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"exit timer panic"));
    engine.reset().unwrap();

    assert_eq!(
        component_state(&strategy_id.inner()).unwrap(),
        ComponentState::Ready
    );
    engine
        .run(Some(0.into()), Some(1.into()), None, false)
        .unwrap();
}

#[rstest]
fn test_managed_stop_skips_later_callback_at_same_timestamp() {
    let mut engine = create_engine();
    engine
        .add_strategy(TestStrategy::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("MANAGED-STOP-001")),
            manage_stop: true,
            market_exit_interval_ms: 100,
            ..Default::default()
        }))
        .unwrap();

    engine
        .run(Some(0.into()), Some(1.into()), None, true)
        .unwrap();
    let clock = engine.kernel().trader.borrow().get_component_clocks()[0].clone();
    let end = clock.borrow().timestamp_ns() + DurationNanos::new(100_000_000);
    let fired = Rc::new(Cell::new(false));
    let flag = fired.clone();
    let callback = TimeEventCallback::RustLocal(Rc::new(move |_| flag.set(true)));
    clock
        .borrow_mut()
        .set_time_alert_ns("zzz", end, Some(callback), None)
        .unwrap();

    engine.end().unwrap();

    assert_eq!(engine.backtest_end(), Some(end));
    assert!(!fired.get());
}

thread_local! {
    static ANALYSIS_CACHE: RefCell<Option<Rc<RefCell<Cache>>>> = const { RefCell::new(None) };
    static ANALYSIS_CACHE_MUTABLE: RefCell<Vec<bool>> = const { RefCell::new(Vec::new()) };
}

#[derive(Debug)]
struct CacheBorrowStatistic;

impl PortfolioStatistic for CacheBorrowStatistic {
    type Item = f64;

    fn name(&self) -> String {
        "Cache Borrow".to_string()
    }

    fn calculate_from_returns(&self, _returns: &Returns) -> Option<f64> {
        ANALYSIS_CACHE.with_borrow(|cache| {
            let mutable = cache.as_ref().unwrap().try_borrow_mut().is_ok();
            ANALYSIS_CACHE_MUTABLE.with_borrow_mut(|results| results.push(mutable));
        });

        None
    }

    fn calculate_from_realized_pnls(&self, _realized_pnls: &[f64]) -> Option<f64> {
        None
    }

    fn calculate_from_positions(&self, _positions: &[Position]) -> Option<f64> {
        None
    }
}

#[rstest]
fn test_post_run_analysis_blocks_cache_mutation(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument_id = crypto_perpetual_ethusdt.id();
    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt))
        .unwrap();
    let data = vec![quote(instrument_id, "1000.00", "1000.10", 1)];
    engine.add_data(data, None, true, true).unwrap();
    engine
        .kernel()
        .portfolio
        .borrow_mut()
        .register_statistic(Arc::new(CacheBorrowStatistic));
    ANALYSIS_CACHE.set(Some(engine.kernel().cache.clone()));

    engine.run(None, None, None, false).unwrap();

    ANALYSIS_CACHE.set(None);
    assert_eq!(ANALYSIS_CACHE_MUTABLE.take(), [false]);
}

#[rstest]
fn test_end_completes_managed_stop_before_reset() {
    let (mut engine, strategy_id) = create_engine_with_strategy(true);

    let result = engine.run(
        Some(UnixNanos::from(0)),
        Some(UnixNanos::from(1)),
        None,
        false,
    );

    assert!(result.is_ok());
    assert_eq!(
        component_state(&strategy_id.inner()).unwrap(),
        ComponentState::Stopped
    );
    assert!(engine.kernel().trader.borrow().is_stopped());

    engine.reset().unwrap();

    assert_eq!(
        component_state(&strategy_id.inner()).unwrap(),
        ComponentState::Ready,
    );
    engine
        .run(Some(0.into()), Some(1.into()), None, false)
        .unwrap();
}

#[rstest]
#[case(None)]
#[case(Some(true))]
#[case(Some(false))]
fn test_new_forces_drop_instruments_on_reset_false(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] user_value: Option<bool>,
) {
    use nautilus_common::cache::CacheConfig;

    let config = match user_value {
        None => BacktestEngineConfig::builder().build(),
        Some(value) => BacktestEngineConfig::builder()
            .cache(
                CacheConfig::builder()
                    .drop_instruments_on_reset(value)
                    .build()
                    .unwrap(),
            )
            .build(),
    };

    let mut engine = BacktestEngine::new(config).unwrap();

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

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    engine.kernel().trader.borrow_mut().initialize().unwrap();
    engine.reset().unwrap();

    assert!(
        engine
            .kernel()
            .cache
            .borrow()
            .instrument(&instrument_id)
            .is_some(),
        "instrument must survive engine.reset(); user-supplied \
         drop_instruments_on_reset={user_value:?} must not leak through",
    );
}

#[rstest]
fn test_reset_resets_order_emulator_state(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let data_commands = register_data_command_handler("DataEngine.queue_execute.backtest_reset");
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    let order = create_stop_market_order(&crypto_perpetual_ethusdt);
    let command = create_submit_order_command(&order);
    engine
        .kernel()
        .cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    let order_emulator = engine.kernel().order_emulator.emulator();
    let mut order_emulator = order_emulator.borrow_mut();
    order_emulator.cache_submit_order_command(command.clone());
    order_emulator.handle_submit_order(&command);
    drop(order_emulator);
    data_commands.clear();

    engine.kernel().trader.borrow_mut().initialize().unwrap();
    engine.reset().unwrap();

    let commands = data_commands.get_messages();
    let emulator = engine.kernel().order_emulator.get_emulator();
    assert!(emulator.subscribed_quotes().is_empty());
    assert!(emulator.subscribed_trades().is_empty());
    assert!(emulator.get_matching_core(&instrument_id).is_none());
    assert!(commands.iter().any(|command| matches!(
        command,
        DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(command))
            if command.instrument_ids == [instrument_id]
    )));
}

#[rstest]
fn test_reset_repeats_strategy_order_ids_and_clears_gtd_alert() {
    #[derive(Debug)]
    struct GtdStrategy {
        core: StrategyCore,
        instrument_id: InstrumentId,
        order_list_ids: Rc<RefCell<Vec<OrderListId>>>,
    }

    nautilus_strategy!(GtdStrategy);

    impl DataActor for GtdStrategy {
        fn on_start(&mut self) -> anyhow::Result<()> {
            let mut ids = self.order_list_ids.borrow_mut();
            let (tif, expiry) = if ids.is_empty() {
                (TimeInForce::Gtd, Some(3.into()))
            } else {
                (TimeInForce::Gtc, None)
            };

            ids.push(self.order().generate_order_list_id());
            drop(ids);
            let order = self
                .order()
                .limit()
                .instrument_id(self.instrument_id)
                .order_side(OrderSide::Buy)
                .quantity(Quantity::from("1.000"))
                .price(Price::from("900.00"))
                .time_in_force(tif)
                .maybe_expire_time(expiry)
                .call();
            self.submit_order(order, None, None, None)
        }
    }

    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let order_list_ids = Rc::new(RefCell::new(Vec::new()));
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(GtdStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("RESET-GTD-001")),
                manage_gtd_expiry: true,
                ..Default::default()
            }),
            instrument_id,
            order_list_ids: Rc::clone(&order_list_ids),
        })
        .unwrap();

    let quote = |ts| {
        Data::Quote(QuoteTick::new(
            instrument_id,
            Price::from("1000.00"),
            Price::from("1001.00"),
            Quantity::from("3.000"),
            Quantity::from("4.000"),
            UnixNanos::new(ts),
            UnixNanos::new(ts),
        ))
    };

    engine
        .add_data(vec![quote(1), quote(4)], None, true, true)
        .unwrap();

    engine
        .run(Some(1.into()), Some(2.into()), None, false)
        .unwrap();
    let id = ClientOrderId::from("O-19700101-000000-001-001-1");
    assert_eq!(
        engine.kernel().cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Accepted
    );
    let strategy_id = StrategyId::from("RESET-GTD-001");
    let has_gtd_timer = || {
        try_get_actor_unchecked::<GtdStrategy>(&strategy_id.inner())
            .unwrap()
            .has_gtd_expiry_timer(&id)
    };

    assert!(has_gtd_timer());

    engine.reset().unwrap();
    assert!(!has_gtd_timer());
    engine
        .run(Some(1.into()), Some(4.into()), None, false)
        .unwrap();

    let cache = engine.kernel().cache.borrow();
    let order = cache.order(&id).unwrap();
    assert_eq!(order.time_in_force(), TimeInForce::Gtc);
    assert_eq!(order.status(), OrderStatus::Accepted);
    let list_id = OrderListId::from("OL-19700101-000000-001-001-1");
    assert_eq!(*order_list_ids.borrow(), vec![list_id, list_id]);
}

#[rstest]
fn test_reset_clears_component_timers_and_preserves_default_handler() {
    #[derive(Debug)]
    struct TimerActor {
        core: DataActorCore,
        received: Rc<RefCell<Vec<Ustr>>>,
    }

    nautilus_actor!(TimerActor);

    impl DataActor for TimerActor {
        fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
            self.received.borrow_mut().push(event.name);
            Ok(())
        }
    }

    let mut engine = create_engine();
    let received = Rc::new(RefCell::new(Vec::new()));
    engine
        .add_actor(TimerActor {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(ActorId::from("ResetTimerActor")),
                ..Default::default()
            }),
            received: Rc::clone(&received),
        })
        .unwrap();

    let clock = engine.kernel().trader.borrow().get_component_clocks()[0].clone();
    clock
        .borrow_mut()
        .set_time_alert_ns("old", 3.into(), None, None)
        .unwrap();
    engine
        .run(Some(1.into()), Some(2.into()), None, false)
        .unwrap();
    assert_eq!(clock.borrow().timer_names(), vec!["old"]);

    engine.reset().unwrap();
    clock
        .borrow_mut()
        .set_time_alert_ns("new", 4.into(), None, None)
        .unwrap();
    engine
        .run(Some(1.into()), Some(5.into()), None, false)
        .unwrap();

    assert_eq!(*received.borrow(), vec![Ustr::from("new")]);
}

#[rstest]
fn test_reset_clears_kernel_named_callbacks_and_start_time() {
    let mut engine = create_engine();
    let clock = engine.kernel().clock.clone();
    let callback = TimeEventCallback::from(|_: TimeEvent| {});
    clock
        .borrow_mut()
        .set_time_alert_ns("previous-run", 3.into(), Some(callback), None)
        .unwrap();
    engine
        .run(Some(1.into()), Some(2.into()), None, false)
        .unwrap();
    assert_eq!(engine.kernel().ts_started(), Some(1.into()));

    engine.reset().unwrap();

    assert_eq!(engine.kernel().ts_started(), None);
    assert_eq!(clock.borrow().timestamp_ns(), UnixNanos::default());
    let error = clock
        .borrow_mut()
        .set_time_alert_ns("previous-run", 3.into(), None, None)
        .unwrap_err();
    assert!(error.to_string().contains("No callbacks provided"));
}

#[rstest]
fn test_reset_clears_strategy_contingent_quantity() {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let strategy_id = StrategyId::from("RESET-OTO-001");
    let trader_id = engine.trader_id();
    let child_id = ClientOrderId::from("RESET-CHILD");
    let account_id = AccountId::from("BINANCE-001");
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(TestStrategy::new(StrategyConfig {
            strategy_id: Some(strategy_id),
            manage_contingent_orders: true,
            ..Default::default()
        }))
        .unwrap();

    let child_order = || {
        let mut child = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(child_id)
            .side(OrderSide::Sell)
            .price(Price::from("1100.00"))
            .quantity(Quantity::from("2.000"))
            .build();
        child
            .apply(TestOrderEventStubs::submitted(&child, account_id))
            .unwrap();
        let venue_id = VenueOrderId::from("RESET-VENUE-CHILD");
        child
            .apply(TestOrderEventStubs::accepted(&child, account_id, venue_id))
            .unwrap();
        child
    };

    let publish = |event| {
        let topic = get_event_order_topic(strategy_id);
        msgbus::publish_order_event(topic, &event);
    };

    let cached_status = |engine: &BacktestEngine| {
        engine
            .kernel()
            .cache
            .borrow()
            .order(&child_id)
            .unwrap()
            .status()
    };

    let start = Some(UnixNanos::new(1));
    engine.run(start, start, None, true).unwrap();
    let mut parent = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("RESET-PARENT"))
        .side(OrderSide::Buy)
        .price(Price::from("1000.00"))
        .quantity(Quantity::from("2.000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .build();
    parent
        .apply(TestOrderEventStubs::submitted(&parent, account_id))
        .unwrap();
    let venue_id = VenueOrderId::from("RESET-VENUE-PARENT");
    parent
        .apply(TestOrderEventStubs::accepted(&parent, account_id, venue_id))
        .unwrap();
    let fill = OrderFilledTestBuilder::new(&parent, &instrument)
        .last_qty(Quantity::from("1.000"))
        .without_position_id()
        .build();
    parent.apply(fill.clone()).unwrap();

    let cache = Rc::clone(&engine.kernel().cache);
    cache
        .borrow_mut()
        .add_order(parent, None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child_order(), None, None, false)
        .unwrap();
    publish(fill);
    assert_eq!(cached_status(&engine), OrderStatus::PendingUpdate);

    // Keep the first run's quantity change pending
    clear_command_queues();
    engine.reset().unwrap();
    engine.run(start, start, None, true).unwrap();

    let child = child_order();
    let updated = OrderUpdatedSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(child_id)
        .maybe_venue_order_id(child.venue_order_id())
        .account_id(account_id)
        .quantity(child.quantity())
        .maybe_price(child.price())
        .build();
    cache
        .borrow_mut()
        .add_order(child, None, None, false)
        .unwrap();
    publish(OrderEventAny::Updated(updated));

    assert_eq!(cached_status(&engine), OrderStatus::Accepted);
}

fn run_strategy_for_reset(manage_stop: bool) -> (BacktestEngine, StrategyId) {
    let (mut engine, strategy_id) = create_engine_with_strategy(manage_stop);
    engine
        .run(Some(1.into()), Some(2.into()), None, manage_stop)
        .unwrap();

    if manage_stop {
        engine
            .kernel()
            .trader
            .borrow_mut()
            .stop_strategy(&strategy_id)
            .unwrap();
        assert!(
            try_get_actor_unchecked::<TestStrategy>(&strategy_id.inner())
                .unwrap()
                .is_exiting()
        );
    }

    (engine, strategy_id)
}

#[rstest]
#[case::stopped(false, ComponentState::Stopped)]
#[case::managed_stop_pending(true, ComponentState::Running)]
fn test_reset_can_retry_after_factory_borrow(
    #[case] manage_stop: bool,
    #[case] initial_state: ComponentState,
) {
    let (mut engine, strategy_id) = run_strategy_for_reset(manage_stop);
    let factory = try_get_actor_unchecked::<TestStrategy>(&strategy_id.inner())
        .unwrap()
        .order_factory_rc();
    factory.borrow_mut().set_client_order_id_count(7);

    let borrowed = factory.borrow();
    let error = engine.reset().unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Cannot reset strategy order factory")
    );
    assert_eq!(borrowed.client_order_id_count(), 7);
    assert_eq!(
        component_state(&strategy_id.inner()).unwrap(),
        initial_state
    );
    drop(borrowed);

    engine.reset().unwrap();
    assert_eq!(factory.borrow().client_order_id_count(), 0);
    assert_eq!(
        component_state(&strategy_id.inner()).unwrap(),
        ComponentState::Ready
    );
}

#[rstest]
fn test_reset_rejects_component_borrow_in_lifecycle_hook() {
    #[derive(Debug)]
    struct ResetStrategy {
        core: StrategyCore,
        engine: Weak<RefCell<BacktestEngine>>,
    }

    nautilus_strategy!(ResetStrategy);

    impl DataActor for ResetStrategy {
        fn on_reset(&mut self) -> anyhow::Result<()> {
            self.engine.upgrade().unwrap().borrow_mut().reset()
        }
    }

    let engine = Rc::new(RefCell::new(create_engine()));
    let strategy_id = StrategyId::from("RESET-BORROW-001");
    engine
        .borrow_mut()
        .add_strategy(ResetStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }),
            engine: Rc::downgrade(&engine),
        })
        .unwrap();

    let error = reset_component(&strategy_id.inner()).unwrap_err();

    assert_eq!(
        error.to_string(),
        "Component 'RESET-BORROW-001' is already mutably borrowed"
    );
}

#[rstest]
#[case::kernel(true, "Cannot reset kernel clock")]
#[case::strategy(false, "Cannot reset clock for MANAGED-STOP-001")]
fn test_reset_can_retry_after_clock_borrow(
    #[case] kernel_clock: bool,
    #[case] error_context: &str,
) {
    let (mut engine, strategy_id) = run_strategy_for_reset(true);
    let clock = if kernel_clock {
        engine.kernel().clock.clone()
    } else {
        engine.kernel().trader.borrow().get_component_clocks()[0].clone()
    };

    let borrowed = clock.borrow_mut();

    let error = engine.reset().unwrap_err();

    assert!(error.to_string().contains(error_context));
    assert_eq!(
        component_state(&strategy_id.inner()).unwrap(),
        ComponentState::Running
    );
    drop(borrowed);

    engine.reset().unwrap();
    assert_eq!(
        component_state(&strategy_id.inner()).unwrap(),
        ComponentState::Ready
    );
}

#[rstest]
fn test_reset_rewinds_externally_registered_strategy() {
    let mut engine = create_engine();
    let strategy_id = StrategyId::from("RESET-EXTERNAL-001");

    let mut strategy = TestStrategy::new(StrategyConfig {
        strategy_id: Some(strategy_id),
        manage_gtd_expiry: true,
        ..Default::default()
    });

    let external_clock = VirtualClock::new();
    external_clock.set_time(2.into());
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(external_clock));
    let callback = TimeEventCallback::from(|_: TimeEvent| {});
    clock
        .borrow_mut()
        .register_default_handler(callback.clone());
    let mut trader = engine.kernel().trader.borrow_mut();
    trader
        .prepare_strategy_for_registration(&mut strategy)
        .unwrap();
    strategy
        .strategy_core_mut()
        .register(
            engine.trader_id(),
            clock.clone(),
            engine.kernel().cache.clone(),
            engine.kernel().portfolio.clone(),
        )
        .unwrap();
    strategy.initialize().unwrap();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(engine.trader_id())
        .strategy_id(strategy_id)
        .instrument_id(crypto_perpetual_ethusdt().id())
        .client_order_id(ClientOrderId::from("RESET-EXTERNAL-GTD"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("900.00"))
        .time_in_force(TimeInForce::Gtd)
        .expire_time(3.into())
        .build();
    strategy.set_gtd_expiry(&order).unwrap();

    let factory = strategy.order_factory_rc();
    register_component_actor(strategy);
    trader
        .add_strategy_id_with_subscriptions::<TestStrategy>(strategy_id)
        .unwrap();
    assert!(trader.get_component_clocks().is_empty());
    drop(trader);

    clock
        .borrow_mut()
        .set_time_alert_ns("external-alert", 4.into(), Some(callback), None)
        .unwrap();

    let start = Some(UnixNanos::new(1));
    engine.run(start, start, None, false).unwrap();
    assert_eq!(factory.borrow().client_order_id_count(), 1);
    assert_eq!(
        clock.borrow().timer_names(),
        vec!["GTD-EXPIRY:RESET-EXTERNAL-GTD", "external-alert"],
    );

    engine.reset().unwrap();

    assert_eq!(factory.borrow().client_order_id_count(), 0);
    assert_eq!(clock.borrow().timer_names(), vec!["external-alert"]);
    assert_eq!(
        clock.borrow().next_time_ns("external-alert"),
        Some(4.into())
    );
    assert_eq!(clock.borrow().timestamp_ns(), UnixNanos::new(2));
    assert_eq!(
        component_state(&strategy_id.inner()).unwrap(),
        ComponentState::Ready
    );
}

#[rstest]
fn test_standalone_strategy_reset_preserves_order_sequences() {
    let (mut engine, strategy_id) = create_engine_with_strategy(false);
    engine
        .run(Some(1.into()), Some(2.into()), None, false)
        .unwrap();
    let factory = try_get_actor_unchecked::<TestStrategy>(&strategy_id.inner())
        .unwrap()
        .order_factory_rc();
    factory.borrow_mut().set_client_order_id_count(7);
    factory.borrow_mut().set_order_list_id_count(9);

    reset_component(&strategy_id.inner()).unwrap();

    let factory = factory.borrow();
    assert_eq!(factory.client_order_id_count(), 7);
    assert_eq!(factory.order_list_id_count(), 9);
}

#[rstest]
fn test_reset_repeats_native_algorithm_spawn_ids() {
    #[derive(Debug)]
    struct SpawnAlgorithm {
        core: ExecutionAlgorithmCore,
        ids: Rc<RefCell<Vec<ClientOrderId>>>,
        reset_probe_id: ClientOrderId,
    }

    impl DataActor for SpawnAlgorithm {
        fn on_reset(&mut self) -> anyhow::Result<()> {
            let sequence = self.core.spawn_sequence(&self.reset_probe_id);
            anyhow::ensure!(
                sequence == Some(1),
                "Expected first probe spawn, found {sequence:?}"
            );
            Ok(())
        }
    }

    nautilus_execution_algorithm!(SpawnAlgorithm, {
        fn on_order(&mut self, mut order: OrderAny) -> anyhow::Result<()> {
            let child = self.spawn_market(
                &mut order,
                Quantity::from("1.000"),
                TimeInForce::Gtc,
                false,
                None,
                false,
            )?;
            self.ids.borrow_mut().push(child.client_order_id());
            Ok(())
        }
    });

    #[derive(Debug)]
    struct AlgorithmStrategy {
        core: StrategyCore,
        instrument_id: InstrumentId,
        algorithm_id: ExecAlgorithmId,
        primary_id: ClientOrderId,
        reset_probe_id: ClientOrderId,
    }

    nautilus_strategy!(AlgorithmStrategy);

    impl DataActor for AlgorithmStrategy {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_quotes(self.instrument_id, None, None);
            Ok(())
        }

        fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
            let order = self
                .order()
                .market()
                .instrument_id(self.instrument_id)
                .order_side(OrderSide::Buy)
                .quantity(Quantity::from("1.000"))
                .exec_algorithm_id(self.algorithm_id)
                .client_order_id(self.primary_id)
                .call();
            self.submit_order(order, None, None, None)
        }

        fn on_reset(&mut self) -> anyhow::Result<()> {
            let entry = ActorEntry::<SpawnAlgorithm>::find(&self.algorithm_id.inner()).unwrap();
            entry.step(|algo| {
                let sequence = algo.core.spawn_sequence(&self.primary_id);
                anyhow::ensure!(
                    sequence.is_none(),
                    "Found a stale spawn sequence: {sequence:?}"
                );
                let _ = algo.core.spawn_client_order_id(&self.reset_probe_id);
                Ok(())
            })??;

            Ok(())
        }
    }

    let primary_id = ClientOrderId::from("RESET-PRIMARY");
    let reset_probe_id = ClientOrderId::from("RESET-PROBE");
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    engine.add_instrument(&instrument).unwrap();
    let ids = Rc::new(RefCell::new(Vec::new()));
    let algorithm_id = ExecAlgorithmId::from("ResetSpawn");
    engine
        .add_exec_algorithm(SpawnAlgorithm {
            core: ExecutionAlgorithmCore::new(ExecutionAlgorithmConfig {
                exec_algorithm_id: Some(algorithm_id),
                ..Default::default()
            }),
            ids: Rc::clone(&ids),
            reset_probe_id,
        })
        .unwrap();

    engine
        .add_strategy(AlgorithmStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("RESET-ALGO-001")),
                ..Default::default()
            }),
            instrument_id: instrument.id(),
            algorithm_id,
            primary_id,
            reset_probe_id,
        })
        .unwrap();

    let quote = QuoteTick::new(
        instrument.id(),
        Price::from("1000.00"),
        Price::from("1001.00"),
        Quantity::from("3.000"),
        Quantity::from("4.000"),
        1.into(),
        1.into(),
    );

    engine
        .add_data(vec![Data::Quote(quote)], None, true, true)
        .unwrap();

    engine.run(None, None, None, false).unwrap();
    engine.reset().unwrap();
    engine.run(None, None, None, false).unwrap();

    assert_eq!(
        *ids.borrow(),
        vec![ClientOrderId::from("RESET-PRIMARY-E1"); 2]
    );
}

#[rstest]
#[rstest]
#[case::enum_handle(true)]
#[case::concrete_handle(false)]
fn test_reset_restarts_seeded_fill_model(#[case] enum_handle: bool) {
    let mut engine = create_engine();
    let model = DefaultFillModel::new(0.5, 0.5, Some(42)).unwrap();
    let mut handle = if enum_handle {
        FillModelAny::Default(model).into()
    } else {
        FillModelHandle::new(model)
    };

    engine.change_fill_model(Venue::from("BINANCE"), handle.clone());
    let start = Some(UnixNanos::new(1));
    engine.run(start, start, None, false).unwrap();

    let expected = [
        false, false, false, true, true, true, false, false, true, true, false, false,
    ];

    let outcome = std::array::from_fn::<_, 12, _>(|_| handle.is_slipped().unwrap());
    assert_eq!(outcome, expected);

    engine.reset().unwrap();

    let outcome = std::array::from_fn::<_, 12, _>(|_| handle.is_slipped().unwrap());
    assert_eq!(outcome, expected);
}
