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
    any::Any,
    cell::{Cell, RefCell},
    fmt::Debug,
    process::Command,
    rc::Rc,
    sync::atomic::{AtomicU32, Ordering},
};

use indexmap::IndexMap;
use jiff::civil::{Time, Weekday};
use log::LevelFilter;
use nautilus_backtest::{
    config::{BacktestEngineConfig, SimulatedVenueConfig},
    engine::BacktestEngine,
    modules::{
        AccountAdjustmentOutcome, CfdSwapModule, ExchangeContext, FXRolloverInterestModule,
        SimulationModule, SimulationModuleHandle, SimulationModuleResult,
    },
    result::CanonicalBacktestResult,
};
use nautilus_common::{
    actor::{
        CallbackDispatchError, DataActor, DataActorCore, DataActorNative, QueuedCallbackScope,
        callback_failure, callbacks_queued,
        data_actor::DataActorConfig,
        drain_callbacks,
        registry::{ActorAccessError, ActorEntry, try_get_actor_unchecked},
    },
    component::Component,
    enums::ComponentState,
    greeks::GreeksCalculator,
    logging::{config::LoggerConfig, logging_shutdown, writer::FileWriterConfig},
    msgbus::{self, ShareableMessageHandler, TypedHandler},
    nautilus_actor,
    signal::Signal,
    timer::{TimeEvent, TimeEventCallback},
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos, datetime::get_timezone};
use nautilus_data::engine::{DataEngine, config::DataEngineConfig};
use nautilus_execution::{
    engine::{ExecutionEngine, stubs::StubExecutionClient},
    models::{
        fee::{FeeModelAny, FeeModelHandle, FixedFeeModel, MakerTakerFeeModel},
        latency::{LatencyModelHandle, StaticLatencyModel},
    },
};
use nautilus_indicators::{
    average::ema::ExponentialMovingAverage,
    indicator::{Indicator, MovingAverage},
};
#[cfg(feature = "defi")]
use nautilus_model::enums::CurrencyType;
use nautilus_model::{
    accounts::{Account, AccountAny},
    data::{
        Bar, BarSpecification, BarType, BookOrder, CustomData, Data, DataBatch, DataType,
        FundingRateUpdate, HasTsInit, IndexPriceUpdate, InstrumentClose, MarkPriceUpdate,
        OrderBookDelta, QuoteTick, TradeTick,
        stubs::{StubCustomData, stub_custom_data},
    },
    enums::{
        AccountType, AggregationSource, AggressorSide, AssetClass, BarAggregation, BarIntervalType,
        BookAction, BookType, ContingencyType, ExerciseStyle, InstrumentCloseType, LiquiditySide,
        OmsType, OptionKind, OptionPremiumStyle, OrderSide, OrderStatus, OrderType,
        PositionAdjustmentType, PositionSide, PriceType, SettlementType, TimeInForce,
        TrailingOffsetType, TriggerType,
    },
    events::{
        AccountState, OrderAccepted, OrderEventAny, OrderEventType, OrderFilled, OrderInitialized,
        OrderModifyRejected, OrderSubmitted, OrderTriggered, OrderUpdated, PositionClosed,
        PositionOpened,
    },
    identifiers::{
        AccountId, ActorId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, PositionId,
        StrategyId, Symbol, TradeId, Venue,
    },
    instruments::{
        CryptoPerpetual, Equity, IndexInstrument, Instrument, InstrumentAny, OptionContract,
        stubs::{
            audusd_sim, betting, crypto_option_btc_deribit, crypto_perpetual_ethusdt,
            default_fx_ccy, futures_contract_es,
        },
    },
    orders::{Order, OrderAny},
    position::Position,
    types::{Currency, ERROR_PRICE, Money, Price, Quantity},
};
use nautilus_portfolio::config::PortfolioConfig;
use nautilus_system::trader::Trader;
use nautilus_trading::{
    ExecutionAlgorithm, ExecutionAlgorithmConfig, ExecutionAlgorithmCore, Strategy, StrategyConfig,
    StrategyCore, TwapAlgorithm, TwapAlgorithmConfig, nautilus_execution_algorithm,
    nautilus_strategy,
};
use rstest::*;
use rust_decimal::{Decimal, prelude::ToPrimitive};
use rust_decimal_macros::dec;
use tempfile::TempDir;
use ustr::Ustr;
struct EmptyStrategy {
    core: StrategyCore,
}

impl EmptyStrategy {
    fn new() -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("EMPTY-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
        }
    }
}

nautilus_strategy!(EmptyStrategy);

impl Debug for EmptyStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(EmptyStrategy)).finish()
    }
}

impl DataActor for EmptyStrategy {}

struct FailingStartStrategy {
    core: StrategyCore,
    fail_dispatch: bool,
}

impl FailingStartStrategy {
    fn new(fail_dispatch: bool) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("FAILING-START-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            fail_dispatch,
        }
    }
}

nautilus_strategy!(FailingStartStrategy);

impl Debug for FailingStartStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(FailingStartStrategy)).finish()
    }
}

impl DataActor for FailingStartStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(InstrumentId::from("ETHUSDT-PERP.BINANCE"), None, None);
        anyhow::ensure!(
            !nautilus_common::runner::data_cmd_queue_is_empty(),
            "Expected startup subscription to remain queued",
        );

        if self.fail_dispatch {
            latch_publication_failure();
        }

        anyhow::bail!("simulated backtest strategy start failure")
    }
}

struct EmptyActor {
    core: DataActorCore,
}

impl EmptyActor {
    fn new() -> Self {
        let config = DataActorConfig {
            actor_id: Some(ActorId::from("EMPTY-ACTOR-001")),
            ..Default::default()
        };
        Self {
            core: DataActorCore::new(config),
        }
    }
}

nautilus_actor!(EmptyActor);

impl Debug for EmptyActor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(EmptyActor)).finish()
    }
}

impl DataActor for EmptyActor {}

struct CustomDataRecorder {
    core: DataActorCore,
    data_type: DataType,
    received: Rc<RefCell<Vec<i64>>>,
}

impl CustomDataRecorder {
    fn new(data_type: DataType, received: Rc<RefCell<Vec<i64>>>) -> Self {
        let config = DataActorConfig {
            actor_id: Some(ActorId::from("CUSTOM-DATA-RECORDER")),
            ..Default::default()
        };
        Self {
            core: DataActorCore::new(config),
            data_type,
            received,
        }
    }
}

nautilus_actor!(CustomDataRecorder);

impl Debug for CustomDataRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(CustomDataRecorder)).finish()
    }
}

impl DataActor for CustomDataRecorder {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_data(self.data_type.clone(), None, None);
        Ok(())
    }

    fn on_data(&mut self, data: &CustomData) -> anyhow::Result<()> {
        let payload = data
            .data
            .as_any()
            .downcast_ref::<StubCustomData>()
            .ok_or_else(|| anyhow::anyhow!("Expected StubCustomData"))?;
        self.received.borrow_mut().push(payload.value);
        Ok(())
    }
}

#[derive(Debug)]
struct NestedSignalActor {
    core: DataActorCore,
    first: bool,
    instrument_id: InstrumentId,
    data_engine: Rc<RefCell<DataEngine>>,
    trace: Rc<RefCell<Vec<(ActorId, Ustr)>>>,
}

nautilus_actor!(NestedSignalActor);

impl DataActor for NestedSignalActor {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.record_entry("start");
        self.subscribe_signal("a", Some(if self.first { 100 } else { 10 }));

        if self.first {
            self.subscribe_signal("ready", None);
        } else {
            self.publish_signal("ready", "startup".into(), self.clock().timestamp_ns());
        }

        self.record("returned");
        Ok(())
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        self.record_entry("quote");
        self.subscribe_signal("b", None);
        self.publish_signal("a", "outer".into(), quote.ts_event);
        self.record("returned");
        Ok(())
    }

    fn on_signal(&mut self, signal: &Signal) -> anyhow::Result<()> {
        self.record_entry(signal.name.as_str());
        self.unsubscribe_signal(signal.name.as_str());
        if signal.name == "ready" {
            self.subscribe_quotes(self.instrument_id, None, None);
        } else if self.first && signal.name == "a" {
            self.publish_signal("b", "nested".into(), signal.ts_event);
            self.subscribe_book_deltas(
                self.instrument_id,
                BookType::L2_MBP,
                None,
                None,
                true,
                None,
            );
        }

        self.record("returned");
        Ok(())
    }
}

impl NestedSignalActor {
    fn record_entry(&self, name: &str) {
        let entry = ActorEntry::<Self>::find(&self.core.actor_id().inner()).unwrap();
        assert_eq!(entry.read(|_| ()), Err(ActorAccessError::Busy));
        assert!(self.data_engine.try_borrow_mut().is_ok());
        assert!(
            !self
                .cache_rc()
                .borrow_mut()
                .has_order_book(&self.instrument_id)
        );
        self.record(name);
    }

    fn record(&self, name: &str) {
        self.trace
            .borrow_mut()
            .push((self.core.actor_id(), name.into()));
    }
}

#[rstest]
fn test_nested_signal_settles_before_book_subscription(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    let trace = Rc::new(RefCell::new(Vec::new()));
    let first = ActorId::from("FIRST");
    let second = ActorId::from("SECOND");
    for id in [first, second] {
        engine
            .add_actor(NestedSignalActor {
                core: DataActorCore::new(DataActorConfig {
                    actor_id: Some(id),
                    ..Default::default()
                }),
                first: id == first,
                instrument_id,
                data_engine: engine.kernel().data_engine.clone(),
                trace: trace.clone(),
            })
            .unwrap();
    }

    engine
        .add_data(
            vec![quote(instrument_id, "1000.00", "1001.00", 1)],
            None,
            true,
            true,
        )
        .unwrap();

    engine.run(None, None, None, true).unwrap();

    let expected = [
        (first, "start"),
        (second, "start"),
        (first, "ready"),
        (first, "quote"),
        (first, "a"),
        (second, "a"),
        (first, "b"),
    ]
    .map(|(id, name)| [(id, Ustr::from(name)), (id, Ustr::from("returned"))]);
    assert_eq!(trace.borrow().as_slice(), expected.as_flattened());

    {
        let cache = engine.kernel().cache.borrow();
        let book = cache.order_book(&instrument_id).unwrap();
        assert_eq!(
            (book.instrument_id, book.book_type),
            (instrument_id, BookType::L2_MBP)
        );
    }

    engine.end().unwrap();
}

#[rstest]
fn test_startup_panic_discards_callbacks_until_reset(
    #[values(false, true)] previously_queued: bool,
) {
    #[derive(Debug)]
    struct Publisher {
        core: DataActorCore,
        data: CustomData,
        panic_on_start: bool,
    }

    nautilus_actor!(Publisher);

    impl DataActor for Publisher {
        #[expect(
            clippy::panic_in_result_fn,
            reason = "the regression requires the first startup hook to unwind after publishing"
        )]
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.publish_data(&self.data.data_type, &self.data);
            assert!(!std::mem::take(&mut self.panic_on_start), "startup panic");
            Ok(())
        }
    }

    let mut engine = create_engine();
    let data = stub_custom_data(1, 7, None, None);
    let received = Rc::new(RefCell::new(Vec::new()));
    let recorder = CustomDataRecorder::new(data.data_type.clone(), received.clone());
    engine.add_actor(recorder).unwrap();
    engine
        .add_actor(Publisher {
            core: DataActorCore::new(DataActorConfig::default()),
            data,
            panic_on_start: true,
        })
        .unwrap();

    let queued_delivery = previously_queued.then(QueuedCallbackScope::enter);

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        engine.run(None, None, None, true)
    }))
    .unwrap_err();

    assert_eq!(panic.downcast_ref::<&str>(), Some(&"startup panic"));
    assert_eq!(callbacks_queued(), previously_queued);
    assert_eq!(drain_callbacks(1), Ok(false));

    for result in [engine.end(), engine.run(None, None, None, true)] {
        assert_eq!(
            result.unwrap_err().downcast_ref::<CallbackDispatchError>(),
            Some(&CallbackDispatchError::RuntimeUnwound),
        );
    }

    assert!(received.borrow().is_empty());
    let canonical = engine.get_canonical_result().unwrap().to_bytes().unwrap();
    let result: serde_json::Value = serde_json::from_slice(&canonical).unwrap();
    assert_eq!(result["run"]["outcome"], "failed");

    engine.reset().unwrap();
    engine.run(None, None, None, false).unwrap();
    assert_eq!(received.borrow().as_slice(), [7]);
    assert_eq!(callbacks_queued(), previously_queued);
    drop(queued_delivery);
}

#[rstest]
#[case::replay(false)]
#[case::standalone_end(true)]
fn test_panic_discards_callbacks_during_replay_or_end(
    #[case] panic_on_stop: bool,
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    #[derive(Debug)]
    struct Publisher {
        core: DataActorCore,
        data: CustomData,
        instrument_id: InstrumentId,
        panic_on_stop: bool,
    }

    nautilus_actor!(Publisher);

    impl Publisher {
        fn publish_and_panic(&self) -> ! {
            self.publish_data(&self.data.data_type, &self.data);
            panic!("publisher panic")
        }
    }

    impl DataActor for Publisher {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_quotes(self.instrument_id, None, None);
            Ok(())
        }

        fn on_quote(&mut self, _: &QuoteTick) -> anyhow::Result<()> {
            if !self.panic_on_stop {
                self.publish_and_panic();
            }

            Ok(())
        }

        fn on_stop(&mut self) -> anyhow::Result<()> {
            if self.panic_on_stop {
                self.publish_and_panic();
            }

            Ok(())
        }
    }

    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    let received = Rc::new(RefCell::new(Vec::new()));
    let data = stub_custom_data(1, 7, None, None);
    let recorder = CustomDataRecorder::new(data.data_type.clone(), received.clone());
    engine
        .add_actor(Publisher {
            core: DataActorCore::new(DataActorConfig::default()),
            data,
            instrument_id,
            panic_on_stop,
        })
        .unwrap();

    engine.add_actor(recorder).unwrap();
    engine
        .add_data(
            vec![quote(instrument_id, "1000.00", "1001.00", 1)],
            None,
            true,
            true,
        )
        .unwrap();

    if panic_on_stop {
        engine.run(None, None, None, true).unwrap();
    }

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if panic_on_stop {
            engine.end()
        } else {
            engine.run(None, None, None, true)
        }
    }))
    .unwrap_err();

    assert_eq!(panic.downcast_ref::<&str>(), Some(&"publisher panic"));
    assert!(!callbacks_queued());
    assert_eq!(drain_callbacks(1), Ok(false));
    assert!(received.borrow().is_empty());

    if panic_on_stop {
        assert_eq!(
            engine.kernel().trader.borrow().state(),
            ComponentState::Stopping
        );
        assert_eq!(
            engine.reset().unwrap_err().to_string(),
            "Invalid state trigger STOPPING -> RESET",
        );
    }

    assert_eq!(
        engine
            .end()
            .unwrap_err()
            .downcast_ref::<CallbackDispatchError>(),
        Some(&CallbackDispatchError::RuntimeUnwound),
    );
    engine.dispose();
    assert!(engine.kernel().trader.borrow().is_disposed());
    assert!(engine.kernel().trader.borrow().actor_ids().is_empty());
}

// One more signal than the backtest callback drain budget
const TIMER_SIGNAL_COUNT: usize = 1025;

#[derive(Debug)]
struct TimerSignalActor {
    core: DataActorCore,
    instrument_id: InstrumentId,
    data_engine: Rc<RefCell<DataEngine>>,
    trace: Rc<RefCell<Vec<(String, u64, bool)>>>,
}

nautilus_actor!(TimerSignalActor);

impl DataActor for TimerSignalActor {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        self.subscribe_signal("timer", None);

        for name in ["b_observe", "a_publish"] {
            self.clock().set_time_alert_ns(name, 2.into(), None, None)?;
        }

        Ok(())
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        self.record(quote.bid_price.to_string());
        Ok(())
    }

    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
        self.record(event.name.to_string());
        if event.name.as_str() == "a_publish" {
            for i in 1..=TIMER_SIGNAL_COUNT {
                self.publish_signal("timer", i.to_string(), event.ts_event);
            }

            self.record("published".to_owned());
        }

        Ok(())
    }

    fn on_signal(&mut self, signal: &Signal) -> anyhow::Result<()> {
        self.record(signal.value.clone());
        if signal.value.parse::<usize>()? == TIMER_SIGNAL_COUNT {
            self.subscribe_book_deltas(
                self.instrument_id,
                BookType::L2_MBP,
                None,
                None,
                true,
                None,
            );
        }

        Ok(())
    }
}

impl TimerSignalActor {
    fn record(&self, name: String) {
        let entry = ActorEntry::<Self>::find(&self.core.actor_id().inner()).unwrap();
        assert_eq!(entry.read(|_| ()), Err(ActorAccessError::Busy));
        assert!(self.data_engine.try_borrow_mut().is_ok());
        let has_book = self
            .cache_rc()
            .borrow_mut()
            .has_order_book(&self.instrument_id);
        self.trace
            .borrow_mut()
            .push((name, self.core.timestamp_ns().as_u64(), has_book));
    }
}

#[rstest]
fn test_same_timestamp_timers_settle_queued_signals(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    let trace = Rc::new(RefCell::new(Vec::new()));
    engine
        .add_actor(TimerSignalActor {
            core: DataActorCore::new(DataActorConfig::default()),
            instrument_id,
            data_engine: engine.kernel().data_engine.clone(),
            trace: trace.clone(),
        })
        .unwrap();

    let quotes = [
        ("1000.00", 1),
        ("1000.01", 2),
        ("1000.02", 2),
        ("1000.03", 3),
    ]
    .map(|(bid, ts)| quote(instrument_id, bid, "1001.00", ts));
    engine.add_data(quotes.into(), None, true, true).unwrap();

    engine.run(None, None, None, true).unwrap();
    engine.end().unwrap();

    let mut expected = vec![
        ("1000.00".to_owned(), 1, false),
        ("1000.01".to_owned(), 2, false),
        ("1000.02".to_owned(), 2, false),
        ("a_publish".to_owned(), 2, false),
        ("published".to_owned(), 2, false),
    ];
    expected.extend((1..=TIMER_SIGNAL_COUNT).map(|i| (i.to_string(), 2, false)));
    expected.extend([
        ("b_observe".to_owned(), 2, true),
        ("1000.03".to_owned(), 3, true),
    ]);
    assert_eq!(*trace.borrow(), expected);
}

struct RecurringTimerShutdownActor {
    core: DataActorCore,
    fired: Rc<Cell<u32>>,
}

impl RecurringTimerShutdownActor {
    fn new(fired: Rc<Cell<u32>>) -> Self {
        let config = DataActorConfig {
            actor_id: Some(ActorId::from("RECURRING-TIMER-SHUTDOWN")),
            ..Default::default()
        };
        Self {
            core: DataActorCore::new(config),
            fired,
        }
    }
}

nautilus_actor!(RecurringTimerShutdownActor);

impl Debug for RecurringTimerShutdownActor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(RecurringTimerShutdownActor))
            .finish()
    }
}

impl DataActor for RecurringTimerShutdownActor {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.clock().set_timer_ns(
            "recurring",
            DurationNanos::from_secs(1),
            None,
            None,
            None,
            None,
            None,
        )
    }

    fn on_time_event(&mut self, _event: &TimeEvent) -> anyhow::Result<()> {
        self.fired.set(self.fired.get() + 1);
        self.shutdown_system(Some("stop recurring timer test".to_string()));
        Ok(())
    }
}

struct EmptyExecutionAlgorithm {
    core: ExecutionAlgorithmCore,
}

impl EmptyExecutionAlgorithm {
    fn new() -> Self {
        let config = ExecutionAlgorithmConfig {
            exec_algorithm_id: Some(ExecAlgorithmId::from("EMPTY-EXEC-001")),
            ..Default::default()
        };
        Self {
            core: ExecutionAlgorithmCore::new(config),
        }
    }
}

impl Debug for EmptyExecutionAlgorithm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(EmptyExecutionAlgorithm)).finish()
    }
}

impl DataActor for EmptyExecutionAlgorithm {}

nautilus_execution_algorithm!(EmptyExecutionAlgorithm, {
    fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
        Ok(())
    }
});

struct EmaCross {
    core: StrategyCore,
    instrument_id: InstrumentId,
    trade_size: Quantity,
    ema_fast: ExponentialMovingAverage,
    ema_slow: ExponentialMovingAverage,
    prev_fast_above: Option<bool>,
}

impl EmaCross {
    fn new(
        instrument_id: InstrumentId,
        trade_size: Quantity,
        fast_period: usize,
        slow_period: usize,
    ) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("EMA_CROSS-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            trade_size,
            ema_fast: ExponentialMovingAverage::new(fast_period, Some(PriceType::Mid)),
            ema_slow: ExponentialMovingAverage::new(slow_period, Some(PriceType::Mid)),
            prev_fast_above: None,
        }
    }

    fn enter(&mut self, side: OrderSide) -> anyhow::Result<()> {
        let instrument_id = self.instrument_id;
        let trade_size = self.trade_size;
        let order = self
            .order()
            .market()
            .instrument_id(instrument_id)
            .order_side(side)
            .quantity(trade_size)
            .call();
        self.submit_order(order, None, None, None)
    }
}

nautilus_strategy!(EmaCross);

impl Debug for EmaCross {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(EmaCross)).finish()
    }
}

impl DataActor for EmaCross {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        self.ema_fast.handle_quote(quote)?;
        self.ema_slow.handle_quote(quote)?;

        if !self.ema_fast.initialized() || !self.ema_slow.initialized() {
            return Ok(());
        }

        let fast = self.ema_fast.value();
        let slow = self.ema_slow.value();
        let fast_above = fast > slow;

        if let Some(prev) = self.prev_fast_above {
            if fast_above && !prev {
                self.enter(OrderSide::Buy)?;
            } else if !fast_above && prev {
                self.enter(OrderSide::Sell)?;
            }
        }

        self.prev_fast_above = Some(fast_above);
        Ok(())
    }
}

struct TwapOrderStrategy {
    core: StrategyCore,
    instrument_id: InstrumentId,
    exec_algorithm_id: ExecAlgorithmId,
    quantity: Quantity,
    horizon_secs: u64,
    submitted: bool,
    submit_on_stop: bool,
}

impl TwapOrderStrategy {
    fn new(
        instrument_id: InstrumentId,
        exec_algorithm_id: ExecAlgorithmId,
        quantity: Quantity,
        horizon_secs: u64,
    ) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TWAP-ORDER-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            exec_algorithm_id,
            quantity,
            horizon_secs,
            submitted: false,
            submit_on_stop: false,
        }
    }
}

nautilus_strategy!(TwapOrderStrategy);

impl Debug for TwapOrderStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(TwapOrderStrategy)).finish()
    }
}

impl DataActor for TwapOrderStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        if self.submit_on_stop || self.submitted {
            return Ok(());
        }

        self.submit_primary()
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        if self.submit_on_stop {
            self.submit_primary()?;
        }
        Ok(())
    }
}

impl TwapOrderStrategy {
    fn submit_primary(&mut self) -> anyhow::Result<()> {
        self.submitted = true;
        let mut params = IndexMap::new();
        params.insert(
            Ustr::from("horizon_secs"),
            Ustr::from(self.horizon_secs.to_string().as_str()),
        );
        params.insert(Ustr::from("interval_secs"), Ustr::from("1.0"));

        let order = self
            .order()
            .market()
            .instrument_id(self.instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(self.quantity)
            .exec_algorithm_id(self.exec_algorithm_id)
            .exec_algorithm_params(params)
            .call();
        self.submit_order(order, None, None, None)
    }
}

struct SnapshotNettingFlip {
    core: StrategyCore,
    instrument_id: InstrumentId,
    trade_size: Quantity,
    tick_count: usize,
}

impl SnapshotNettingFlip {
    fn new(instrument_id: InstrumentId, trade_size: Quantity) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("SNAPSHOT-FLIP-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            trade_size,
            tick_count: 0,
        }
    }

    fn submit_market(&mut self, side: OrderSide) -> anyhow::Result<()> {
        let instrument_id = self.instrument_id;
        let trade_size = self.trade_size;
        let order = self
            .order()
            .market()
            .instrument_id(instrument_id)
            .order_side(side)
            .quantity(trade_size)
            .call();
        self.submit_order(order, None, None, None)
    }
}

nautilus_strategy!(SnapshotNettingFlip);

impl Debug for SnapshotNettingFlip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(SnapshotNettingFlip)).finish()
    }
}

impl DataActor for SnapshotNettingFlip {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        self.tick_count += 1;

        match self.tick_count {
            2 => self.submit_market(OrderSide::Buy)?,
            4 => self.submit_market(OrderSide::Sell)?,
            6 => self.submit_market(OrderSide::Sell)?,
            8 => self.submit_market(OrderSide::Buy)?,
            _ => {}
        }

        Ok(())
    }
}

struct OpenOptionOnQuote {
    core: StrategyCore,
    instrument_id: InstrumentId,
    trade_size: Quantity,
    order_side: OrderSide,
    opened: bool,
    exit_at: Option<UnixNanos>,
}

impl OpenOptionOnQuote {
    fn new(instrument_id: InstrumentId, trade_size: Quantity) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("OPEN-OPTION-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            trade_size,
            order_side: OrderSide::Buy,
            opened: false,
            exit_at: None,
        }
    }
}

nautilus_strategy!(OpenOptionOnQuote);

impl Debug for OpenOptionOnQuote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(OpenOptionOnQuote)).finish()
    }
}

impl DataActor for OpenOptionOnQuote {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_reset(&mut self) -> anyhow::Result<()> {
        self.opened = false;
        Ok(())
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        if self.exit_at == Some(quote.ts_init) {
            return self.close_all_positions(
                self.instrument_id,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            );
        }

        if self.opened {
            return Ok(());
        }
        self.opened = true;
        let instrument_id = self.instrument_id;
        let trade_size = self.trade_size;
        let order_side = self.order_side;
        let order = self
            .order()
            .market()
            .instrument_id(instrument_id)
            .order_side(order_side)
            .quantity(trade_size)
            .call();
        self.submit_order(order, None, None, None)
    }
}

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

#[cfg(feature = "defi")]
mod defi {
    use std::{cell::RefCell, fmt::Debug, rc::Rc, sync::Arc};

    use nautilus_backtest::{config::BacktestEngineConfig, engine::BacktestEngine};
    use nautilus_common::{
        actor::{DataActor, DataActorCore, data_actor::DataActorConfig},
        nautilus_actor,
    };
    use nautilus_core::UnixNanos;
    use nautilus_model::{
        defi::{
            AmmType, Block, Blockchain, Chain, DefiData, Dex, DexType, Pool, PoolIdentifier,
            PoolLiquidityUpdate, PoolLiquidityUpdateType, Token,
            data::block::BlockPosition,
            pool_analysis::{
                PoolSnapshot,
                snapshot::{PoolAnalytics, PoolState},
            },
            validation::validate_address,
        },
        identifiers::{ActorId, ClientId, InstrumentId},
    };
    use rstest::rstest;
    use ruint::aliases::U256;
    use ustr::Ustr;

    struct DefiBlockActor {
        core: DataActorCore,
        chain: Blockchain,
        received_blocks: Rc<RefCell<Vec<u64>>>,
    }

    impl DefiBlockActor {
        fn new(chain: Blockchain, received_blocks: Rc<RefCell<Vec<u64>>>) -> Self {
            let config = DataActorConfig {
                actor_id: Some(ActorId::from("DEFI-BLOCK-ACTOR-001")),
                ..Default::default()
            };
            Self {
                core: DataActorCore::new(config),
                chain,
                received_blocks,
            }
        }
    }

    nautilus_actor!(DefiBlockActor);

    impl Debug for DefiBlockActor {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct(stringify!(DefiBlockActor)).finish()
        }
    }

    impl DataActor for DefiBlockActor {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_blocks(self.chain, None, None);
            Ok(())
        }

        fn on_stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn on_block(&mut self, block: &Block) -> anyhow::Result<()> {
            self.received_blocks.borrow_mut().push(block.number);
            Ok(())
        }
    }

    struct DefiPoolActor {
        core: DataActorCore,
        instrument_id: InstrumentId,
    }

    impl DefiPoolActor {
        fn new(instrument_id: InstrumentId) -> Self {
            let config = DataActorConfig {
                actor_id: Some(ActorId::from("DEFI-POOL-ACTOR-001")),
                ..Default::default()
            };
            Self {
                core: DataActorCore::new(config),
                instrument_id,
            }
        }
    }

    nautilus_actor!(DefiPoolActor);

    impl Debug for DefiPoolActor {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct(stringify!(DefiPoolActor)).finish()
        }
    }

    impl DataActor for DefiPoolActor {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_pool(self.instrument_id, None, None);
            Ok(())
        }

        fn on_stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[rstest]
    fn test_run_routes_defi_blocks_to_actor_subscription() {
        let config = BacktestEngineConfig {
            bypass_logging: true,
            run_analysis: false,
            ..Default::default()
        };
        let mut engine = BacktestEngine::new(config).unwrap();
        let received_blocks = Rc::new(RefCell::new(Vec::new()));
        let actor = DefiBlockActor::new(Blockchain::Ethereum, Rc::clone(&received_blocks));
        engine.add_actor(actor).unwrap();

        let block_1 = Block::new(
            "0x1".to_string(),
            "0x0".to_string(),
            1,
            Ustr::from("miner"),
            30_000_000,
            21_000,
            UnixNanos::from(10),
            Some(Blockchain::Ethereum),
        );
        let block_2 = Block::new(
            "0x2".to_string(),
            "0x1".to_string(),
            2,
            Ustr::from("miner"),
            30_000_000,
            21_000,
            UnixNanos::from(20),
            Some(Blockchain::Ethereum),
        );

        engine
            .add_defi_data(
                vec![DefiData::Block(block_2), DefiData::Block(block_1)],
                None,
                true,
            )
            .unwrap();

        assert!(
            engine
                .kernel()
                .data_engine
                .borrow()
                .registered_clients()
                .contains(&ClientId::from("BACKTEST"))
        );

        engine.run(None, None, None, false).unwrap();

        assert_eq!(*received_blocks.borrow(), vec![1, 2]);
        assert_eq!(engine.kernel().data_engine.borrow().data_count(), 2);
    }

    #[rstest]
    fn test_run_replays_defi_pool_snapshot_and_events_into_profiler_state() {
        let config = BacktestEngineConfig {
            bypass_logging: true,
            run_analysis: false,
            ..Default::default()
        };
        let mut engine = BacktestEngine::new(config).unwrap();
        let pool = defi_pool();
        let instrument_id = pool.instrument_id;
        let snapshot = defi_pool_snapshot(instrument_id, 5, 0, 0);
        let mint = defi_liquidity_update(&pool, PoolLiquidityUpdateType::Mint, 6, 0, 0, 1_000);
        let owner = mint.owner;
        let burn = defi_liquidity_update(&pool, PoolLiquidityUpdateType::Burn, 6, 1, 0, 400);

        engine.add_actor(DefiPoolActor::new(instrument_id)).unwrap();
        engine
            .add_defi_data(
                vec![
                    DefiData::Block(defi_block(4, 1)),
                    DefiData::PoolLiquidityUpdate(burn),
                    DefiData::PoolSnapshot(snapshot),
                    DefiData::PoolLiquidityUpdate(mint),
                    DefiData::Pool(pool),
                ],
                None,
                true,
            )
            .unwrap();

        engine.run(None, None, None, false).unwrap();

        let cache = engine.kernel().cache.borrow();
        let profiler = cache
            .pool_profiler(&instrument_id)
            .expect("Pool profiler should be cached");
        let position = profiler
            .get_position(&owner, -10, 10)
            .expect("Position should be cached");

        assert!(profiler.is_initialized);
        assert_eq!(profiler.analytics.total_mints, 1);
        assert_eq!(profiler.analytics.total_burns, 1);
        assert_eq!(profiler.get_active_liquidity(), 600);
        assert_eq!(profiler.get_total_liquidity_from_active_positions(), 600);
        assert_eq!(position.liquidity, 600);
        assert_eq!(
            profiler.last_processed_event.as_ref().map(|pos| (
                pos.number,
                pos.transaction_index,
                pos.log_index
            )),
            Some((6, 1, 0))
        );
        assert_eq!(engine.iteration(), 5);
    }

    fn defi_pool() -> Pool {
        let chain = Arc::new(Chain::new(Blockchain::Base, 8453));
        let dex = Arc::new(Dex::new(
            (*chain).clone(),
            DexType::UniswapV3,
            "0x0000000000000000000000000000000000000fac",
            1,
            AmmType::CLAMM,
            "PoolCreated",
            "Swap",
            "Mint",
            "Burn",
            "Collect",
        ));
        let token0 = Token::new(
            Arc::clone(&chain),
            validate_address("0x0000000000000000000000000000000000000001").unwrap(),
            "USD Coin".to_string(),
            "USDC".to_string(),
            6,
        );
        let token1 = Token::new(
            Arc::clone(&chain),
            validate_address("0x0000000000000000000000000000000000000002").unwrap(),
            "Wrapped Ether".to_string(),
            "WETH".to_string(),
            18,
        );
        let pool_address = validate_address("0x0000000000000000000000000000000000000003").unwrap();

        Pool::new(
            chain,
            dex,
            pool_address,
            PoolIdentifier::from_address(pool_address),
            1,
            token0,
            token1,
            Some(500),
            Some(10),
            UnixNanos::from(2),
        )
    }

    fn defi_block(number: u64, timestamp: u64) -> Block {
        Block::new(
            format!("0x{number:064x}"),
            "0x0000000000000000000000000000000000000000000000000000000000000000".to_string(),
            number,
            Ustr::from("miner"),
            30_000_000,
            21_000,
            UnixNanos::from(timestamp),
            Some(Blockchain::Base),
        )
    }

    fn defi_pool_snapshot(
        instrument_id: InstrumentId,
        block: u64,
        transaction_index: u32,
        log_index: u32,
    ) -> PoolSnapshot {
        PoolSnapshot::new(
            instrument_id,
            PoolState::default(),
            Vec::new(),
            Vec::new(),
            PoolAnalytics::default(),
            defi_block_position(block, transaction_index, log_index),
            UnixNanos::from(20),
            UnixNanos::from(20),
        )
    }

    fn defi_liquidity_update(
        pool: &Pool,
        kind: PoolLiquidityUpdateType,
        block: u64,
        transaction_index: u32,
        log_index: u32,
        liquidity: u128,
    ) -> PoolLiquidityUpdate {
        PoolLiquidityUpdate::new(
            pool.chain.clone(),
            pool.dex.clone(),
            pool.instrument_id,
            pool.pool_identifier,
            kind,
            block,
            defi_transaction_hash(block, transaction_index, log_index),
            transaction_index,
            log_index,
            None,
            validate_address("0x0000000000000000000000000000000000000004").unwrap(),
            liquidity,
            U256::ZERO,
            U256::ZERO,
            -10,
            10,
            UnixNanos::from(30),
            UnixNanos::from(30),
        )
    }

    fn defi_block_position(block: u64, transaction_index: u32, log_index: u32) -> BlockPosition {
        BlockPosition::new(
            block,
            defi_transaction_hash(block, transaction_index, log_index),
            transaction_index,
            log_index,
        )
    }

    fn defi_transaction_hash(block: u64, transaction_index: u32, log_index: u32) -> String {
        format!(
            "0x{block:016x}{transaction_index:08x}{log_index:08x}{:032x}",
            0
        )
    }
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

fn create_engine() -> BacktestEngine {
    create_engine_with_fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
}

fn create_engine_with_fee_model(fee_model: FeeModelHandle) -> BacktestEngine {
    create_engine_with_config(BacktestEngineConfig::default(), fee_model)
}

fn create_engine_with_config(
    config: BacktestEngineConfig,
    fee_model: FeeModelHandle,
) -> BacktestEngine {
    create_engine_with_modules(config, fee_model, Vec::new())
}

fn create_engine_with_modules(
    config: BacktestEngineConfig,
    fee_model: FeeModelHandle,
    modules: Vec<SimulationModuleHandle>,
) -> BacktestEngine {
    let mut engine = BacktestEngine::new(config).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(fee_model)
        .modules(modules)
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();
    engine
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
fn test_add_custom_data_bypasses_market_setup_and_replays_in_order(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let config = BacktestEngineConfig {
        bypass_logging: true,
        run_analysis: false,
        ..Default::default()
    };
    let mut engine = BacktestEngine::new(config).unwrap();
    let first = stub_custom_data(2, 2, None, None);
    let second = stub_custom_data(1, 1, None, None);
    let unscoped_data_type = first.data_type.clone();
    // DataType identifiers scope catalog paths, not messaging topics.
    let instrument_id = crypto_perpetual_ethusdt.id();
    let third = stub_custom_data(4, 4, None, Some(instrument_id.to_string()));
    let fourth = stub_custom_data(3, 3, None, Some(instrument_id.to_string()));
    let received = Rc::new(RefCell::new(Vec::new()));

    engine
        .add_actor(CustomDataRecorder::new(
            unscoped_data_type,
            Rc::clone(&received),
        ))
        .unwrap();
    engine
        .add_data(
            vec![Data::Custom(first), Data::Custom(second)],
            None,
            true,
            true,
        )
        .unwrap();
    engine
        .add_data(
            vec![Data::Custom(third), Data::Custom(fourth)],
            None,
            true,
            true,
        )
        .unwrap();

    assert!(
        engine
            .kernel()
            .data_engine
            .borrow()
            .registered_clients()
            .is_empty()
    );

    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();
    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt))
        .unwrap();

    let data_count_before_run = engine.kernel().data_engine.borrow().data_count();
    engine.run(None, None, None, false).unwrap();

    assert_eq!(*received.borrow(), vec![1, 2, 3, 4]);
    assert_eq!(engine.get_result().iterations, 4);
    assert_eq!(
        engine.kernel().data_engine.borrow().data_count(),
        data_count_before_run + 4
    );
    engine.dispose();
}

fn create_eur_base_margin_engine() -> BacktestEngine {
    let config = BacktestEngineConfig {
        bypass_logging: true,
        ..Default::default()
    };
    let mut engine = BacktestEngine::new(config).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 EUR")])
        .base_currency(Currency::EUR())
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();
    engine
}

fn quote_tick(instrument_id: InstrumentId, bid: &str, ask: &str, ts: u64) -> QuoteTick {
    QuoteTick::new(
        instrument_id,
        Price::from(bid),
        Price::from(ask),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        ts.into(),
        ts.into(),
    )
}

fn quote(instrument_id: InstrumentId, bid: &str, ask: &str, ts: u64) -> Data {
    Data::Quote(quote_tick(instrument_id, bid, ask, ts))
}

fn trade(instrument_id: InstrumentId, price: &str, size: &str, ts: u64) -> Data {
    Data::Trade(TradeTick::new(
        instrument_id,
        Price::from(price),
        Quantity::from(size),
        AggressorSide::NoAggressor,
        TradeId::from("T-001"),
        ts.into(),
        ts.into(),
    ))
}

fn option_underlying_equity(venue: Venue) -> InstrumentAny {
    InstrumentAny::Equity(
        Equity::builder()
            .instrument_id(InstrumentId::from(format!("AAPL.{venue}").as_str()))
            .raw_symbol(Symbol::from("AAPL"))
            .currency(Currency::USD())
            .price_precision(2)
            .price_increment(Price::from("0.01"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    )
}

fn option_contract(venue: Venue, expiration_ns: UnixNanos) -> InstrumentAny {
    InstrumentAny::OptionContract(
        OptionContract::builder()
            .instrument_id(InstrumentId::from(
                format!("AAPL240315C00150000.{venue}").as_str(),
            ))
            .raw_symbol(Symbol::from("AAPL240315C00150000"))
            .asset_class(AssetClass::Equity)
            .exchange(Ustr::from(venue.as_str()))
            .underlying(Ustr::from("AAPL"))
            .underlying_instrument_id(InstrumentId::new(Symbol::from("AAPL"), venue))
            .settlement_type(SettlementType::Physical)
            .option_kind(OptionKind::Call)
            .strike_price(Price::from("150.00"))
            .quote_currency(Currency::USD())
            .settlement_currency(Currency::USD())
            .strike_currency(Currency::USD())
            .activation_ns(UnixNanos::default())
            .expiration_ns(expiration_ns)
            .price_precision(2)
            .price_increment(Price::from("0.01"))
            .multiplier(Quantity::from(100))
            .lot_size(Quantity::from(1))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    )
}

fn quote_with_size(instrument_id: InstrumentId, bid: &str, ask: &str, size: &str, ts: u64) -> Data {
    Data::Quote(QuoteTick::new(
        instrument_id,
        Price::from(bid),
        Price::from(ask),
        Quantity::from(size),
        Quantity::from(size),
        ts.into(),
        ts.into(),
    ))
}

fn bid_delta(instrument_id: InstrumentId, price: &str, sequence: u64, ts: u64) -> Data {
    Data::BookDelta(OrderBookDelta::new(
        instrument_id,
        BookAction::Add,
        BookOrder::new(
            OrderSide::Buy,
            Price::from(price),
            Quantity::from("1.000"),
            sequence,
        ),
        0,
        sequence,
        ts.into(),
        ts.into(),
    ))
}

fn bar_with_aggregation(
    instrument_id: InstrumentId,
    aggregation_source: AggregationSource,
    ts: u64,
) -> Data {
    let bar_type = BarType::new(
        instrument_id,
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Mid),
        aggregation_source,
    );
    Data::Bar(Bar::new(
        bar_type,
        Price::from("1000.00"),
        Price::from("1001.00"),
        Price::from("999.00"),
        Price::from("1000.50"),
        Quantity::from("10.000"),
        ts.into(),
        ts.into(),
    ))
}

#[rstest]
fn test_run_with_empty_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt))
        .unwrap();

    let result = engine.run(None, None, None, false);
    assert!(result.is_ok());

    let bt_result = engine.get_result();
    assert_eq!(bt_result.iterations, 0);
    assert_eq!(bt_result.total_orders, 0);
}

#[rstest]
fn test_run_with_empty_data_and_new_york_cfd_swap_rollover() {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("SIM"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USD")])
        .modules(vec![SimulationModuleHandle::new(
            CfdSwapModule::new_with_time_zone(
                vec![],
                Time::constant(17, 0, 0, 0),
                Weekday::Wednesday,
                get_timezone("America/New_York").unwrap(),
            ),
        )])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    engine.run(None, None, None, false).unwrap();
}

#[rstest]
fn test_run_with_empty_data_and_fx_rollover() {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("SIM"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USD")])
        .modules(vec![SimulationModuleHandle::new(
            FXRolloverInterestModule::new(vec![]),
        )])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    engine.run(None, None, None, false).unwrap();
}

#[rstest]
fn test_run_with_empty_data_does_not_advance_recurring_timer() {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let fired = Rc::new(Cell::new(0));
    engine
        .add_actor(RecurringTimerShutdownActor::new(Rc::clone(&fired)))
        .unwrap();

    let start = UnixNanos::from(10_000_000_000_u64);
    engine.run(Some(start), None, None, false).unwrap();

    assert_eq!(fired.get(), 0);
    assert_eq!(engine.kernel().clock.borrow().timestamp_ns(), start);
}

#[rstest]
fn test_add_data_reregisters_deregistered_venue_on_next_batch() {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let first = InstrumentId::from("A.FIRST");
    let second = InstrumentId::from("B.SECOND");
    let first_client = ClientId::from("FIRST");
    let second_client = ClientId::from("SECOND");
    let data = vec![
        quote(first, "11.00", "11.10", 1),
        quote(second, "20.00", "20.10", 2),
    ];
    engine.add_data(data, None, false, true).unwrap();
    engine
        .kernel()
        .data_engine
        .borrow_mut()
        .deregister_client(&second_client);

    let data = vec![quote(second, "21.00", "21.10", 3)];
    engine.add_data(data, None, false, true).unwrap();

    let clients = engine.kernel().data_engine.borrow().registered_clients();
    assert_eq!(clients, [first_client, second_client]);
}

#[rstest]
fn test_add_data_rejects_empty(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt))
        .unwrap();

    let err = engine.add_data(vec![], None, true, true).unwrap_err();
    assert!(err.to_string().contains("data was empty"), "got: {err}");
}

#[rstest]
fn test_add_data_rejects_unknown_instrument(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument_id = crypto_perpetual_ethusdt.id();
    // Note: instrument intentionally NOT added to engine.

    let quotes = vec![quote(instrument_id, "1000.00", "1000.10", 1)];
    let err = engine.add_data(quotes, None, true, true).unwrap_err();
    assert!(
        err.to_string().contains("not found in the cache"),
        "got: {err}"
    );
}

#[rstest]
fn test_run_rejects_unsorted_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)];
    engine.add_data(quotes, None, true, false).unwrap();

    let err = engine.run(None, None, None, false).unwrap_err();
    assert!(err.to_string().contains("not sorted"), "got: {err}");
}

#[rstest]
fn test_run_rejects_depth_book_without_book_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    // Build an engine with a venue requesting L2 depth, then add only quote
    // ticks (non-book data) for an instrument. `run` must refuse to start.
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)];
    engine.add_data(quotes, None, true, true).unwrap();

    let err = engine.run(None, None, None, false).unwrap_err();
    assert!(
        err.to_string().contains("No order book data found"),
        "got: {err}",
    );
}

#[rstest]
fn test_add_data_rejects_bar_internal_aggregation(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let bars = vec![bar_with_aggregation(
        instrument_id,
        AggregationSource::Internal,
        1_000_000_000,
    )];
    let err = engine.add_data(bars, None, true, true).unwrap_err();
    assert!(
        err.to_string()
            .contains("aggregation_source must be External"),
        "got: {err}",
    );
}

#[rstest]
fn test_add_data_batch_rejects_empty(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt))
        .unwrap();

    let err = engine
        .add_data_batch(DataBatch::from(Vec::<QuoteTick>::new()), None, true, true)
        .unwrap_err();
    assert!(err.to_string().contains("data was empty"), "got: {err}");
}

#[rstest]
fn test_add_data_batch_rejects_unknown_instrument(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument_id = crypto_perpetual_ethusdt.id();
    // Note: instrument intentionally NOT added to engine.

    let quotes = DataBatch::from(vec![quote_tick(instrument_id, "1000.00", "1000.10", 1)]);
    let err = engine.add_data_batch(quotes, None, true, true).unwrap_err();
    assert!(
        err.to_string().contains("not found in the cache"),
        "got: {err}"
    );
}

#[rstest]
fn test_add_data_batch_rejects_bar_internal_aggregation(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let bar = Bar::try_from(bar_with_aggregation(
        instrument_id,
        AggregationSource::Internal,
        1_000_000_000,
    ))
    .unwrap();
    let err = engine
        .add_data_batch(DataBatch::from(vec![bar]), None, true, true)
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("aggregation_source must be External"),
        "got: {err}",
    );
}

#[rstest]
fn test_add_data_batch_sort_flag_matches_add_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = DataBatch::from(vec![quote_tick(
        instrument_id,
        "1000.00",
        "1000.10",
        1_000_000_000,
    )]);
    engine.add_data_batch(quotes, None, true, false).unwrap();

    let err = engine.run(None, None, None, false).unwrap_err();
    assert!(err.to_string().contains("not sorted"), "got: {err}");
}

#[rstest]
fn test_add_data_batch_orders_items_and_merges_with_legacy_stream(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let typed = DataBatch::from(vec![
        quote_tick(instrument_id, "1002.00", "1002.10", 3_000_000_000),
        quote_tick(instrument_id, "1000.00", "1000.10", 1_000_000_000),
    ]);
    let legacy = vec![
        quote(instrument_id, "1001.00", "1001.10", 2_000_000_000),
        quote(instrument_id, "1003.00", "1003.10", 4_000_000_000),
    ];
    engine.add_data_batch(typed, None, true, true).unwrap();
    engine.add_data(legacy, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let result = engine.get_result();
    let replayed: Vec<u64> = engine
        .kernel()
        .cache
        .borrow()
        .quotes(&instrument_id)
        .unwrap()
        .iter()
        .rev()
        .map(|quote| quote.ts_init.as_u64())
        .collect();
    assert_eq!(result.iterations, 4);
    assert_eq!(result.backtest_start, Some(UnixNanos::from(1_000_000_000)));
    assert_eq!(
        replayed,
        vec![1_000_000_000, 2_000_000_000, 3_000_000_000, 4_000_000_000]
    );
}

#[rstest]
fn test_run_with_depth_venue_and_typed_book_batch_succeeds(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    // Typed twin of test_run_with_depth_venue_and_book_data_succeeds: the L2
    // requirement is satisfied only if book-data tracking covers typed batches.
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let deltas = DataBatch::from(vec![
        OrderBookDelta::try_from(bid_delta(instrument_id, "1000.00", 1, 1_000_000_000)).unwrap(),
        OrderBookDelta::try_from(bid_delta(instrument_id, "1000.50", 2, 2_000_000_000)).unwrap(),
    ]);
    engine.add_data_batch(deltas, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();
    assert_eq!(engine.get_result().iterations, 2);
}

#[rstest]
fn test_run_with_depth_venue_and_book_data_succeeds(crypto_perpetual_ethusdt: CryptoPerpetual) {
    // Mirror of test_run_rejects_depth_book_without_book_data with deltas added
    // so the venue's L2 book requirement is satisfied. Catches an inverted
    // depth-vs-data check that the negative test alone would not detect.
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let data = vec![
        quote(instrument_id, "999.90", "1000.10", 900_000_000),
        bid_delta(instrument_id, "1000.00", 1, 1_000_000_000),
        bid_delta(instrument_id, "1000.50", 2, 2_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();
    assert_eq!(engine.get_result().iterations, 3);
}

#[rstest]
fn test_run_depth_check_fires_on_validate_false_path(crypto_perpetual_ethusdt: CryptoPerpetual) {
    // The depth-vs-data check at run time must fire even when add_data is
    // called with validate=false (e.g. the catalog-loading path in node.rs).
    // This locks in the round-1 fix that hoisted has_data/has_book_data
    // bookkeeping out of the validate branch.
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)];
    engine.add_data(quotes, None, false, true).unwrap();

    let err = engine.run(None, None, None, false).unwrap_err();
    assert!(
        err.to_string().contains("No order book data found"),
        "got: {err}",
    );
}

#[rstest]
fn test_add_data_tracks_global_ts_bounds_when_unsorted(crypto_perpetual_ethusdt: CryptoPerpetual) {
    // Two add_data calls with sort=false where neither first nor last element
    // is the global min/max. The engine must still pick the correct global
    // start/end as defaults so run() processes the full range.
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let batch1 = vec![
        quote(instrument_id, "1000.00", "1000.10", 300),
        quote(instrument_id, "1000.50", "1000.60", 100),
        quote(instrument_id, "1001.00", "1001.10", 200),
    ];
    engine.add_data(batch1, None, true, false).unwrap();

    let batch2 = vec![
        quote(instrument_id, "1002.00", "1002.10", 400),
        quote(instrument_id, "1003.00", "1003.10", 50),
    ];
    engine.add_data(batch2, None, true, false).unwrap();

    engine.sort_data();
    engine.run(None, None, None, false).unwrap();

    assert_eq!(engine.backtest_start(), Some(UnixNanos::from(50)));
    assert_eq!(engine.backtest_end(), Some(UnixNanos::from(400)));
}

#[rstest]
fn test_sort_data_unblocks_run_after_unsorted_add(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)];
    engine.add_data(quotes, None, true, false).unwrap();

    // sort_data flips the sorted flag so run no longer rejects.
    engine.sort_data();
    engine.run(None, None, None, false).unwrap();
}

#[rstest]
fn test_clear_data_resets_sorted_flag(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    // Pollute sorted=false, then clear, then add a sorted batch and run.
    engine
        .add_data(
            vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)],
            None,
            true,
            false,
        )
        .unwrap();
    engine.clear_data();
    engine
        .add_data(
            vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)],
            None,
            true,
            true,
        )
        .unwrap();

    engine.run(None, None, None, false).unwrap();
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
fn test_run_processes_quotes(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1000.50", "1000.60", 2_000_000_000),
        quote(instrument_id, "1001.00", "1001.10", 3_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    let result = engine.run(None, None, None, false);
    assert!(result.is_ok());

    let bt_result = engine.get_result();
    assert_eq!(bt_result.iterations, 3);

    // Lifecycle getters must populate after a successful run + end.
    assert!(engine.run_id().is_some());
    let bt_start = engine.backtest_start().expect("backtest_start populated");
    let bt_end = engine.backtest_end().expect("backtest_end populated");
    assert!(bt_end >= bt_start);
}

#[rstest]
fn test_run_processes_scheduled_funding_settlement(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine_with_fee_model(
        FeeModelAny::MakerTaker(MakerTakerFeeModel::new(dec!(0.0002), dec!(0.0004))).into(),
    );
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(SnapshotNettingFlip::new(
            instrument_id,
            Quantity::from("1.000"),
        ))
        .unwrap();

    let data = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("1000.00"),
            UnixNanos::from(2_500_000_000),
            UnixNanos::from(2_500_000_000),
        )),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(480),
            Some(UnixNanos::from(4_000_000_000)),
            UnixNanos::from(3_000_000_000),
            UnixNanos::from(3_000_000_000),
        )),
        quote(instrument_id, "1000.00", "1001.00", 5_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let positions = cache.positions_open(None, Some(&instrument_id), None, None, None);
    let [position] = positions.as_slice() else {
        panic!("expected one open position");
    };
    let account = cache.account(&position.account_id).unwrap();
    let AccountAny::Margin(_) = &*account else {
        panic!("expected margin account");
    };
    let balance = account.balance(Some(Currency::USDT())).unwrap();
    let [adjustment] = position.adjustments.as_slice() else {
        panic!("expected one position adjustment");
    };

    assert_eq!(adjustment.adjustment_type, PositionAdjustmentType::Funding);
    assert_eq!(adjustment.pnl_change, Some(Money::from("-1 USDT")));
    assert_eq!(adjustment.ts_event, UnixNanos::from(4_000_000_000));
    assert_eq!(position.realized_pnl, Some(Money::from("-1.4004 USDT")));
    assert_eq!(balance.total, Money::from("999998.5996 USDT"));

    let result = engine.get_result();
    assert_eq!(result.summary["iterations"], result.iterations.to_string());
    assert_eq!(
        result.summary["total_events"],
        result.total_events.to_string()
    );
    assert_eq!(
        result.summary["orders.total"],
        result.total_orders.to_string(),
    );
    assert_eq!(
        result.summary["orders.open"],
        cache
            .orders_open_count(None, None, None, None, None)
            .to_string()
    );
    assert_eq!(
        result.summary["orders.closed"],
        cache
            .orders_closed_count(None, None, None, None, None)
            .to_string()
    );
    assert_eq!(
        result.summary["orders.emulated"],
        cache
            .orders_emulated_count(None, None, None, None, None)
            .to_string()
    );
    assert_eq!(
        result.summary["orders.inflight"],
        cache
            .orders_inflight_count(None, None, None, None, None)
            .to_string()
    );
    assert_eq!(
        result.summary["positions.total"],
        result.total_positions.to_string(),
    );
    assert_eq!(
        result.summary["positions.open"],
        cache
            .positions_open_count(None, None, None, None, None)
            .to_string()
    );
    assert_eq!(
        result.summary["positions.closed"],
        cache
            .positions_closed_count(None, None, None, None, None)
            .to_string()
    );
    let snapshot_positions = cache.position_snapshots(None, None).len();
    assert_eq!(
        result.summary["positions.snapshots"],
        snapshot_positions.to_string()
    );
    assert_eq!(
        result.summary["positions.total_with_snapshots"],
        (result.total_positions + snapshot_positions).to_string()
    );
    assert_eq!(result.summary["venues.total"], "1");
    assert_eq!(
        result.summary["account.BINANCE.id"],
        account.id().to_string()
    );
    assert_eq!(result.summary["account.BINANCE.type"], "MARGIN");
    assert_eq!(result.summary["account.BINANCE.base_currency"], "None");
    assert_eq!(
        result.summary["account.BINANCE.event_count"],
        account.event_count().to_string()
    );
    assert_eq!(
        result.summary["account.BINANCE.balance.USDT.total"],
        balance.total.to_string(),
    );
    assert_eq!(
        result.summary["account.BINANCE.balance.USDT.free"],
        balance.free.to_string(),
    );
    assert_eq!(
        result.summary["account.BINANCE.balance.USDT.locked"],
        balance.locked.to_string(),
    );
}

#[rstest]
fn test_funding_settlement_generates_one_account_state(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[values(false, true)] shutdown_at_boundary: bool,
) {
    // Same setup as `test_run_processes_scheduled_funding_settlement`, so the balance after the
    // funding payment matches the one asserted there
    let mut engine = create_engine_with_fee_model(
        FeeModelAny::MakerTaker(MakerTakerFeeModel::new(dec!(0.0002), dec!(0.0004))).into(),
    );
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(SnapshotNettingFlip::new(
            instrument_id,
            Quantity::from("1.000"),
        ))
        .unwrap();

    let settlement_ns = UnixNanos::from(4_000_000_000);
    let mut data = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("1000.00"),
            UnixNanos::from(2_500_000_000),
            UnixNanos::from(2_500_000_000),
        )),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(480),
            Some(settlement_ns),
            UnixNanos::from(3_000_000_000),
            UnixNanos::from(3_000_000_000),
        )),
    ];

    if shutdown_at_boundary {
        let mut stop = ShutdownOnTick::new(instrument_id, 3);
        stop.core.change_order_id_tag("002").unwrap();
        engine.add_strategy(stop).unwrap();
        data.push(quote(
            instrument_id,
            "1000.00",
            "1001.00",
            settlement_ns.as_u64(),
        ));
    }

    data.push(quote(instrument_id, "1000.00", "1001.00", 5_000_000_000));
    engine.add_data(data, None, true, true).unwrap();
    let published = Rc::new(RefCell::new(Vec::<AccountState>::new()));
    let handler = TypedHandler::from({
        let published = Rc::clone(&published);
        move |state: &AccountState| published.borrow_mut().push(state.clone())
    });
    msgbus::subscribe_account_state("events.account.*".into(), handler, None);
    engine.run(None, None, None, false).unwrap();

    if shutdown_at_boundary {
        assert_eq!(engine.backtest_end(), Some(settlement_ns));
    }

    let cache = engine.kernel().cache.borrow();
    let positions = cache.positions_open(None, Some(&instrument_id), None, None, None);
    let [position] = positions.as_slice() else {
        panic!("expected one open position");
    };
    let [adjustment] = position.adjustments.as_slice() else {
        panic!("expected one position adjustment");
    };

    assert_eq!(adjustment.ts_event, settlement_ns);
    assert_eq!(adjustment.pnl_change, Some(Money::from("-1 USDT")));
    assert_eq!(adjustment.adjustment_type, PositionAdjustmentType::Funding);

    let account = cache.account(&position.account_id).unwrap();
    let settlement_states: Vec<_> = account
        .events()
        .into_iter()
        .filter(|state| state.ts_event == settlement_ns)
        .collect();

    // The funding payment changes the balance once and leaves the margins unchanged
    assert_eq!(
        settlement_states.len(),
        1,
        "funding settlement generated {} account states; identical balances and margins: {}",
        settlement_states.len(),
        settlement_states
            .windows(2)
            .all(|pair| pair[0].balances == pair[1].balances && pair[0].margins == pair[1].margins),
    );

    let state = &settlement_states[0];
    let prior_state = account
        .events()
        .into_iter()
        .rfind(|state| state.ts_event < settlement_ns)
        .expect("expected an account state before the funding settlement");
    let [balance] = state.balances.as_slice() else {
        panic!("expected one balance");
    };
    assert_eq!(balance.total, Money::from("999998.5996 USDT"));
    assert_eq!(state.margins, prior_state.margins);

    // Account state subscribers see the settlement's state once
    let published_ids: Vec<_> = published
        .borrow()
        .iter()
        .filter(|published| published.ts_event == settlement_ns)
        .map(|published| published.event_id)
        .collect();
    assert_eq!(published_ids, vec![state.event_id]);
}

#[rstest]
fn test_run_settles_distinct_funding_boundaries() {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(SnapshotNettingFlip::new(
            instrument_id,
            Quantity::from("1.000"),
        ))
        .unwrap();
    let first_boundary = UnixNanos::from(4_000_000_000);
    let second_boundary = UnixNanos::from(4_500_000_000);
    let data = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("1000.00"),
            UnixNanos::from(2_500_000_000),
            UnixNanos::from(2_500_000_000),
        )),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(480),
            Some(first_boundary),
            UnixNanos::from(3_000_000_000),
            UnixNanos::from(3_000_000_000),
        )),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.002".parse().unwrap(),
            Some(480),
            Some(second_boundary),
            UnixNanos::from(3_500_000_000),
            UnixNanos::from(3_500_000_000),
        )),
        quote(instrument_id, "1000.00", "1001.00", 5_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let positions = cache.positions_open(None, Some(&instrument_id), None, None, None);
    let [position] = positions.as_slice() else {
        panic!("expected one open position");
    };
    let [first, second] = position.adjustments.as_slice() else {
        panic!("expected two position adjustments");
    };
    assert_eq!(first.ts_event, first_boundary);
    assert_eq!(first.pnl_change, Some(Money::from("-1 USDT")));
    assert_eq!(second.ts_event, second_boundary);
    assert_eq!(second.pnl_change, Some(Money::from("-2 USDT")));
}

#[rstest]
fn test_run_retries_funding_after_same_timestamp_mark_price() {
    let (mut engine, instrument_id) = create_inverse_funding_engine();
    let boundary = UnixNanos::from(3_000_000_000);
    let data = vec![
        quote_with_size(instrument_id, "10000.0", "10001.0", "100000", 1_000_000_000),
        quote_with_size(instrument_id, "10000.0", "10001.0", "100000", 2_000_000_000),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("0.0"),
            UnixNanos::from(2_500_000_000),
            UnixNanos::from(2_500_000_000),
        )),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(480),
            Some(boundary),
            boundary,
            boundary,
        )),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("10000.0"),
            boundary,
            boundary,
        )),
        quote_with_size(instrument_id, "10000.0", "10001.0", "100000", 4_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let positions = cache.positions_open(None, Some(&instrument_id), None, None, None);
    let [position] = positions.as_slice() else {
        panic!("expected one open position");
    };
    let [adjustment] = position.adjustments.as_slice() else {
        panic!("expected one position adjustment");
    };
    assert_eq!(adjustment.ts_event, boundary);
    assert_eq!(adjustment.pnl_change, Some(Money::from("-0.01 BTC")));
}

#[rstest]
fn test_run_stops_on_unpriced_funding_boundary() {
    let (mut engine, instrument_id) = create_inverse_funding_engine();
    let boundary = UnixNanos::from(3_000_000_000);
    let data = vec![
        quote_with_size(instrument_id, "10000.0", "10001.0", "100000", 1_000_000_000),
        quote_with_size(instrument_id, "10000.0", "10001.0", "100000", 2_000_000_000),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("0.0"),
            UnixNanos::from(2_500_000_000),
            UnixNanos::from(2_500_000_000),
        )),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(480),
            Some(boundary),
            boundary,
            boundary,
        )),
        quote_with_size(instrument_id, "10000.0", "10001.0", "100000", 4_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();

    let first_error = engine.run(None, None, None, false).unwrap_err();
    let second_error = engine.run(None, None, None, false).unwrap_err();

    assert!(
        first_error
            .to_string()
            .contains("Funding settlement failed"),
        "unexpected error: {first_error:#}"
    );
    assert_eq!(second_error.to_string(), first_error.to_string());
    assert!(engine.kernel().trader.borrow().is_stopped());
    assert_eq!(engine.backtest_end(), Some(boundary));
}

#[rstest]
fn test_end_stops_on_unpriced_funding_boundary() {
    let (mut engine, instrument_id) = create_inverse_funding_engine();
    let boundary = UnixNanos::from(4_000_000_000);
    let data = vec![
        quote_with_size(instrument_id, "10000.0", "10001.0", "100000", 1_000_000_000),
        quote_with_size(instrument_id, "10000.0", "10001.0", "100000", 2_000_000_000),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("0.0"),
            UnixNanos::from(2_500_000_000),
            UnixNanos::from(2_500_000_000),
        )),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(480),
            Some(boundary),
            UnixNanos::from(3_000_000_000),
            UnixNanos::from(3_000_000_000),
        )),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine
        .run(None, Some(UnixNanos::from(5_000_000_000)), None, true)
        .unwrap();

    let end_error = engine.end().unwrap_err();

    let error = engine.run(None, None, None, false).unwrap_err();

    assert!(
        end_error.to_string().contains("Funding settlement failed"),
        "unexpected error: {end_error:#}"
    );
    assert!(
        error.to_string().contains("Funding settlement failed"),
        "unexpected error: {error:#}"
    );
    assert!(engine.kernel().trader.borrow().is_stopped());
    assert_eq!(engine.backtest_end(), Some(boundary));

    let retry_error = engine.end().unwrap_err();
    assert_eq!(retry_error.to_string(), end_error.to_string());
}

#[rstest]
fn test_run_rejects_late_funding_boundary() {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    let data = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(480),
            Some(UnixNanos::from(2_000_000_000)),
            UnixNanos::from(3_000_000_000),
            UnixNanos::from(3_000_000_000),
        )),
        quote(instrument_id, "1000.00", "1001.00", 4_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();

    let error = engine.run(None, None, None, false).unwrap_err();

    assert!(
        error.to_string().contains("Late funding boundary"),
        "unexpected error: {error:#}"
    );
    assert_eq!(engine.backtest_end(), Some(UnixNanos::from(3_000_000_000)));
}

#[rstest]
fn test_run_rejects_late_interval_funding_boundary() {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    let boundary = UnixNanos::from(60_000_000_000);
    let replay_ts = UnixNanos::from(61_000_000_000);
    let data = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(1),
            None,
            boundary,
            replay_ts,
        )),
        quote(instrument_id, "1000.00", "1001.00", 62_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();

    let error = engine.run(None, None, None, false).unwrap_err();

    assert!(
        error.to_string().contains("Late funding boundary"),
        "unexpected error: {error:#}"
    );
    assert_eq!(engine.backtest_end(), Some(replay_ts));
}

#[rstest]
fn test_reset_cancels_funding_timer() {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    let data = vec![Data::FundingRate(FundingRateUpdate::new(
        instrument_id,
        "0.001".parse().unwrap(),
        Some(480),
        Some(UnixNanos::from(4_000_000_000)),
        UnixNanos::from(1_000_000_000),
        UnixNanos::from(1_000_000_000),
    ))];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, true).unwrap();
    let timer_name = Ustr::from("FUNDING-SETTLEMENT:BINANCE");
    assert!(engine.kernel().clock.borrow().timer_exists(&timer_name));

    engine.reset().unwrap();

    assert!(!engine.kernel().clock.borrow().timer_exists(&timer_name));
}

fn create_inverse_funding_engine() -> (BacktestEngine, InstrumentId) {
    let instrument =
        InstrumentAny::CryptoPerpetual(nautilus_model::instruments::stubs::btcusd_bybit());
    let instrument_id = instrument.id();
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue = SimulatedVenueConfig::builder()
        .venue(Venue::from("BYBIT"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("100 BTC")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue).unwrap();
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(SnapshotNettingFlip::new(
            instrument_id,
            Quantity::from("100000"),
        ))
        .unwrap();
    (engine, instrument_id)
}

fn create_spot_engine(
    account_type: AccountType,
    base_currency: Option<Currency>,
    starting_balance: &str,
    taker_fee: Decimal,
    allow_cash_borrowing: bool,
    latency_model: Option<LatencyModelHandle>,
) -> (BacktestEngine, InstrumentId) {
    let instrument = option_underlying_equity(Venue::from("SIM"));
    let instrument_id = instrument.id();
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue = SimulatedVenueConfig::builder()
        .venue(Venue::from("SIM"))
        .oms_type(OmsType::Netting)
        .account_type(account_type)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from(starting_balance)])
        .maybe_base_currency(base_currency)
        .allow_cash_borrowing(allow_cash_borrowing)
        .maybe_latency_model(latency_model)
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::new(taker_fee, taker_fee)).into())
        .build()
        .unwrap();
    engine.add_venue(venue).unwrap();
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(OpenOnEveryQuote::new(instrument_id, Quantity::from(2500)))
        .unwrap();
    (engine, instrument_id)
}

fn order_fills(engine: &BacktestEngine) -> Vec<(Quantity, Price)> {
    let cache = engine.kernel().cache.borrow();
    let orders = cache.orders(None, None, None, None, None);
    let [order] = orders.as_slice() else {
        panic!("expected one order");
    };
    order
        .events()
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((fill.last_qty, fill.last_px)),
            _ => None,
        })
        .collect()
}

fn expected_equity_fills(ask_size: &str) -> Vec<(Quantity, Price)> {
    if ask_size == "250" {
        vec![
            (Quantity::from(250), Price::from("100.00")),
            (Quantity::from(2250), Price::from("100.01")),
        ]
    } else {
        vec![(Quantity::from(2500), Price::from("100.00"))]
    }
}

fn account_total(engine: &BacktestEngine, venue: &str, currency: Currency) -> Option<Money> {
    engine
        .kernel()
        .cache
        .borrow()
        .account_for_venue(&Venue::from(venue))
        .unwrap()
        .balance_total(Some(currency))
}

#[rstest]
#[case::slippage_multi_currency(
    AccountType::Cash,
    None,
    "250_001 USD",
    Decimal::ZERO,
    "250",
    "Cash account balance would become negative: -21.50 USD",
    "225_001 USD"
)]
#[case::slippage_single_currency(
    AccountType::Cash,
    Some(Currency::USD()),
    "250_001 USD",
    Decimal::ZERO,
    "250",
    "Cash account balance would become negative: -21.50 USD",
    "225_001 USD"
)]
#[case::commission_multi_currency(
    AccountType::Cash,
    None,
    "250_001 USD",
    dec!(0.0001),
    "2500",
    "Cash account balance would become negative: -24.00 USD",
    "250_001 USD"
)]
#[case::commission_single_currency(
    AccountType::Cash,
    Some(Currency::USD()),
    "250_001 USD",
    dec!(0.0001),
    "2500",
    "Cash account balance would become negative: -24.00 USD",
    "250_001 USD"
)]
#[case::commission_partial_fill(
    AccountType::Cash,
    None,
    "250_030 USD",
    dec!(0.0001),
    "250",
    "Cash account balance would become negative: -17.50 USD",
    "225_027.50 USD"
)]
#[case::wallet_slippage(
    AccountType::Wallet,
    None,
    "250_001 USD",
    Decimal::ZERO,
    "250",
    "Wallet account balance total was negative",
    "225_001 USD"
)]
fn test_run_fails_when_fill_cost_exceeds_account_balance(
    #[case] account_type: AccountType,
    #[case] base_currency: Option<Currency>,
    #[case] starting_balance: &str,
    #[case] taker_fee: Decimal,
    #[case] ask_size: &str,
    #[case] expected_error: &str,
    #[case] booked_total: &str,
) {
    let (mut engine, instrument_id) = create_spot_engine(
        account_type,
        base_currency,
        starting_balance,
        taker_fee,
        false,
        None,
    );
    let data = vec![quote_with_size(
        instrument_id,
        "99.99",
        "100.00",
        ask_size,
        1_000_000_000,
    )];
    engine.add_data(data, None, true, true).unwrap();

    let error = engine.run(None, None, None, false).unwrap_err();
    let retry_error = engine.run(None, None, None, false).unwrap_err();

    assert!(
        error.to_string().contains(expected_error),
        "unexpected error: {error:#}"
    );
    assert_eq!(retry_error.to_string(), error.to_string());
    assert!(engine.kernel().trader.borrow().is_stopped());
    assert_eq!(order_fills(&engine), expected_equity_fills(ask_size));
    assert_eq!(
        account_total(&engine, "SIM", Currency::USD()),
        Some(Money::from(booked_total))
    );
    let canonical = engine.get_canonical_result().unwrap().to_bytes().unwrap();
    CanonicalBacktestResult::from_slice(&canonical).unwrap();
    let canonical: serde_json::Value = serde_json::from_slice(&canonical).unwrap();
    assert_eq!(canonical["run"]["outcome"], "failed");
    assert_eq!(
        canonical["diagnostics"],
        serde_json::json!([{"code": "account-balance-rejected"}])
    );

    engine.reset().unwrap();

    assert_eq!(engine.kernel().portfolio.borrow().balance_error(), None);
}

#[rstest]
#[case::multi_currency(None)]
#[case::single_currency(Some(Currency::GBP()))]
fn test_run_fails_when_betting_fill_cost_exceeds_balance(#[case] base_currency: Option<Currency>) {
    let instrument = InstrumentAny::Betting(betting());
    let instrument_id = instrument.id();
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue = SimulatedVenueConfig::builder()
        .venue(Venue::from("BETFAIR"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Betting)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("200.50 GBP")])
        .maybe_base_currency(base_currency)
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue).unwrap();
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(OpenOnEveryQuote::new(
            instrument_id,
            Quantity::from("100.00"),
        ))
        .unwrap();
    let data = vec![quote_with_size(
        instrument_id,
        "1.99",
        "2.00",
        "10.00",
        1_000_000_000,
    )];
    engine.add_data(data, None, true, true).unwrap();

    let error = engine.run(None, None, None, false).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("Betting account balance would become negative: -0.40 GBP"),
        "unexpected error: {error:#}"
    );
    assert!(engine.kernel().trader.borrow().is_stopped());
    assert_eq!(
        order_fills(&engine),
        vec![
            (Quantity::from("10.00"), Price::from("2.00")),
            (Quantity::from("90.00"), Price::from("2.01")),
        ]
    );
    assert_eq!(
        account_total(&engine, "BETFAIR", Currency::GBP()),
        Some(Money::from("180.50 GBP"))
    );
}

#[rstest]
fn test_end_fails_when_latent_fill_cost_exceeds_cash_balance() {
    let latency_model = LatencyModelHandle::new(StaticLatencyModel::new(
        DurationNanos::default(),
        DurationNanos::new(1),
        DurationNanos::default(),
        DurationNanos::default(),
    ));
    let (mut engine, instrument_id) = create_spot_engine(
        AccountType::Cash,
        None,
        "250_001 USD",
        Decimal::ZERO,
        false,
        Some(latency_model),
    );
    let data = vec![quote_with_size(
        instrument_id,
        "99.99",
        "100.00",
        "250",
        1_000_000_000,
    )];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, true).unwrap();

    let error = engine.end().unwrap_err();
    let retry_error = engine.end().unwrap_err();

    assert!(
        error
            .to_string()
            .contains("balance would become negative: -21.50 USD"),
        "unexpected error: {error:#}"
    );
    assert_eq!(retry_error.to_string(), error.to_string());
    assert!(engine.kernel().trader.borrow().is_stopped());
}

#[rstest]
#[case::affordable(false, "2500", "1.00 USD")]
#[case::borrowing_enabled(true, "250", "-21.50 USD")]
fn test_run_books_cash_fill_allowed_by_balance_or_borrowing(
    #[case] allow_cash_borrowing: bool,
    #[case] ask_size: &str,
    #[case] expected_total: &str,
) {
    let (mut engine, instrument_id) = create_spot_engine(
        AccountType::Cash,
        None,
        "250_001 USD",
        Decimal::ZERO,
        allow_cash_borrowing,
        None,
    );
    let data = vec![quote_with_size(
        instrument_id,
        "99.99",
        "100.00",
        ask_size,
        1_000_000_000,
    )];
    engine.add_data(data, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    assert_eq!(order_fills(&engine), expected_equity_fills(ask_size));
    assert_eq!(
        account_total(&engine, "SIM", Currency::USD()),
        Some(Money::from(expected_total))
    );
}

#[rstest]
fn test_run_preserves_cash_balance_micro_profit() {
    let mut instrument = audusd_sim();
    instrument.size_precision = 2;
    instrument.size_increment = Quantity::from("0.01");
    instrument.min_quantity = Some(Quantity::from("0.01"));
    instrument.lot_size = Some(Quantity::from("0.01"));
    let instrument_id = instrument.id();
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue = SimulatedVenueConfig::builder()
        .venue(Venue::from("SIM"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Cash)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1 USD"), Money::zero(Currency::AUD())])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue).unwrap();
    engine.add_instrument(&instrument.into_any()).unwrap();
    engine
        .add_strategy(SnapshotNettingFlip::new(
            instrument_id,
            Quantity::from("0.01"),
        ))
        .unwrap();

    let data = ["0.12340", "0.12340", "0.12350", "0.12350"]
        .into_iter()
        .enumerate()
        .map(|(index, price)| {
            quote_with_size(
                instrument_id,
                price,
                price,
                "1.00",
                (index as u64 + 1) * 1_000_000_000,
            )
        })
        .collect();

    engine.add_data(data, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let positions = cache.positions_closed(None, Some(&instrument_id), None, None, None);
    let expected = Money::from_str_exact("0.000001 USD").unwrap();
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].realized_pnl, Some(expected));
    assert_eq!(
        account_total(&engine, "SIM", Currency::USD()),
        Some(Money::from_str_exact("1.000001 USD").unwrap()),
    );
}

#[rstest]
fn test_instrument_close_precedes_expiration_timer_at_same_timestamp(
    #[values(false, true)] quote_at_expiration: bool,
    #[values(false, true)] invalid_expiry_price: bool,
) {
    let venue = Venue::from("OPRA");
    let expiration_ns = UnixNanos::from(2_000_000_000_u64);
    let underlying = option_underlying_equity(venue);
    let option = option_contract(venue, expiration_ns);
    let underlying_id = underlying.id();
    let option_id = option.id();

    let close_price = if invalid_expiry_price {
        ERROR_PRICE
    } else {
        Price::from("7.25")
    };

    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(venue)
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USD")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();
    engine.add_instrument(&underlying).unwrap();
    engine.add_instrument(&option).unwrap();
    engine
        .add_strategy(OpenOptionOnQuote::new(option_id, Quantity::from(1)))
        .unwrap();

    // Out of the money, so the close fills at `close_price` and a timer-first expiry at zero
    let mut data = vec![
        quote_with_size(
            option_id,
            "5.00",
            "5.10",
            "1",
            expiration_ns.as_u64() - 2_000,
        ),
        trade(
            underlying_id,
            "140.00",
            "100",
            expiration_ns.as_u64() - 1_000,
        ),
        Data::InstrumentClose(InstrumentClose::new(
            option_id,
            close_price,
            InstrumentCloseType::ContractExpired,
            expiration_ns,
            expiration_ns,
        )),
    ];

    if quote_at_expiration {
        data.insert(
            2,
            quote_with_size(option_id, "5.00", "5.10", "1", expiration_ns.as_u64()),
        );
    }

    engine.add_data(data, None, true, true).unwrap();
    engine
        .run(
            Some(UnixNanos::from(expiration_ns.as_u64() - 3_000)),
            Some(expiration_ns),
            None,
            false,
        )
        .unwrap();

    if invalid_expiry_price {
        let cache = engine.kernel().cache.borrow();
        let positions = cache.positions_open(None, Some(&option_id), None, None, None);

        let [position] = positions.as_slice() else {
            panic!("expected the option to remain open after rejecting its expiry price");
        };

        assert_eq!(position.quantity, Quantity::from(1));
        assert_eq!(
            account_total(&engine, "OPRA", Currency::USD()),
            Some(Money::from("999490 USD"))
        );
        return;
    }

    assert_eq!(
        expiration_fill_price(&engine, venue, option_id),
        close_price
    );
}

#[derive(Debug)]
struct TradePriceStrategy {
    core: StrategyCore,
    instrument_ids: [InstrumentId; 2],
    received: Rc<RefCell<Vec<TradeTick>>>,
}

nautilus_strategy!(TradePriceStrategy);

impl DataActor for TradePriceStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        for instrument_id in self.instrument_ids {
            self.subscribe_trades(instrument_id, None, None);
        }

        Ok(())
    }

    fn on_trade(&mut self, tick: &TradeTick) -> anyhow::Result<()> {
        let last = self.cache().price(&tick.instrument_id, PriceType::Last);
        anyhow::ensure!(
            last == Some(tick.price),
            "Cached LAST for {} was {last:?}, expected {}",
            tick.instrument_id,
            tick.price,
        );
        self.received.borrow_mut().push(*tick);
        Ok(())
    }
}

#[rstest]
fn test_synthetic_bar_trades_replay_to_strategy_and_greeks() {
    let venue = Venue::from("BINANCE");
    let now = UnixNanos::from(1_700_000_000_000_000_000_u64);
    let expiry = now + DurationNanos::from_secs(30 * 24 * 60 * 60);
    let underlying = option_underlying_equity(venue);
    let option = option_contract(venue, expiry);
    let underlying_id = underlying.id();
    let option_id = option.id();
    let mut engine = create_engine();
    engine.add_instrument(&underlying).unwrap();
    engine.add_instrument(&option).unwrap();

    let received = Rc::new(RefCell::new(Vec::new()));
    engine
        .add_strategy(TradePriceStrategy {
            core: StrategyCore::new(StrategyConfig::default()),
            instrument_ids: [underlying_id, option_id],
            received: received.clone(),
        })
        .unwrap();

    let mut expected = Vec::new();
    let spec = BarSpecification::new(1, BarAggregation::Minute, PriceType::Last);

    for (instrument, prices, volume, ts_init) in [
        (
            &underlying,
            ["149.50", "150.50", "149.00", "150.00"],
            "7",
            now - DurationNanos::new(1),
        ),
        (&option, ["8.00", "8.75", "7.65", "8.25"], "2", now),
    ] {
        let instrument_id = instrument.id();
        let bar_type = BarType::new(instrument_id, spec, AggregationSource::External);
        let [open, high, low, close] = prices.map(Price::from);
        let ts_event = ts_init - DurationNanos::from_secs(60);

        let bar = Bar::new(
            bar_type,
            open,
            high,
            low,
            close,
            Quantity::from(volume),
            ts_event,
            ts_init,
        );

        let ticks = bar.to_trade_ticks(instrument.size_increment()).unwrap();
        let data = ticks.iter().copied().map(Data::Trade).collect();
        engine.add_data(data, None, true, true).unwrap();
        expected.extend(ticks);
    }

    engine.run(None, None, None, false).unwrap();

    assert_eq!(*received.borrow(), expected);
    assert_eq!(engine.get_result().iterations, 6);
    let cache = &engine.kernel().cache;

    {
        let cache = cache.borrow();
        assert_eq!(
            cache.price(&underlying_id, PriceType::Last),
            Some(Price::from("150.00"))
        );
        assert_eq!(
            cache.price(&option_id, PriceType::Last),
            Some(Price::from("8.25"))
        );
        assert_eq!(cache.price(&underlying_id, PriceType::Mid), None);
        assert_eq!(cache.price(&option_id, PriceType::Mid), None);
    }

    let calculator = GreeksCalculator::new(cache.clone(), engine.kernel().clock.clone());
    let greeks = calculator
        .instrument_greeks(
            option_id,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(now),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(greeks.underlying_price, 150.0);
    assert!((greeks.price - 8.25).abs() < 1e-8);
    engine.dispose();
}

#[rstest]
fn test_option_expiry_uses_same_timestamp_index_price(
    #[values(false, true)] index_first: bool,
    #[values(0, 1)] index_lead_ns: u64,
    #[values(false, true)] streaming: bool,
) {
    let venue = Venue::from("OPRA");
    let expiration_ns = UnixNanos::from(2_000_000_000_u64);
    let entry_ns = expiration_ns.as_u64() - 2_000;
    let underlying_id = InstrumentId::from("SPXW.OPRA");
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    let underlying = IndexInstrument::builder()
        .instrument_id(underlying_id)
        .raw_symbol(Symbol::from("SPXW"))
        .currency(Currency::USD())
        .price_precision(2)
        .size_precision(0)
        .price_increment(Price::from("0.01"))
        .size_increment(Quantity::from(1))
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    engine.add_instrument(&underlying.into()).unwrap();

    let legs = [
        (
            "SPXW-C6135.OPRA",
            "6135.00",
            "9.95",
            "10.05",
            OrderSide::Sell,
            "001",
        ),
        (
            "SPXW-C6145.OPRA",
            "6145.00",
            "0.45",
            "0.55",
            OrderSide::Buy,
            "002",
        ),
    ];

    let mut quotes = Vec::new();

    for (id, strike, bid, ask, side, tag) in legs {
        let InstrumentAny::OptionContract(mut option) = option_contract(venue, expiration_ns)
        else {
            unreachable!();
        };

        option.id = InstrumentId::from(id);
        option.raw_symbol = option.id.symbol;
        option.underlying = Ustr::from("SPXW");
        option.underlying_instrument_id = Some(underlying_id);
        option.settlement_type = Some(SettlementType::Cash);
        option.asset_class = AssetClass::Index;
        option.strike_price = Price::from(strike);
        engine.add_instrument(&option.clone().into()).unwrap();

        let mut strategy = OpenOptionOnQuote::new(option.id, Quantity::from(1));
        strategy.core.change_order_id_tag(tag).unwrap();
        strategy.order_side = side;
        engine.add_strategy(strategy).unwrap();
        quotes.push(quote_with_size(option.id, bid, ask, "10", entry_ns));
    }

    let itm_id = InstrumentId::from(legs[0].0);
    let otm_id = InstrumentId::from(legs[1].0);
    quotes.push(quote_with_size(
        itm_id,
        "9.95",
        "10.05",
        "10",
        expiration_ns.as_u64(),
    ));

    let indices = [
        (entry_ns + 1_000, "6145.11"),
        (expiration_ns.as_u64() - index_lead_ns, "6142.62"),
    ]
    .map(|(ts, price)| {
        Data::IndexPrice(IndexPriceUpdate::new(
            underlying_id,
            Price::from(price),
            ts.into(),
            ts.into(),
        ))
    })
    .to_vec();

    let mut expiry_data = Vec::new();
    let chunk_end = UnixNanos::from(expiration_ns.as_u64() - 2);

    for data in if index_first {
        [indices, quotes]
    } else {
        [quotes, indices]
    } {
        let data = if streaming {
            let (before, after): (Vec<_>, Vec<_>) =
                data.into_iter().partition(|d| d.ts_init() <= chunk_end);
            expiry_data.push(after);
            before
        } else {
            data
        };

        engine.add_data(data, None, true, true).unwrap();
    }

    let start_ns = if streaming {
        engine
            .run(Some(entry_ns.into()), Some(chunk_end), None, true)
            .unwrap();
        engine.clear_data();
        for data in expiry_data {
            engine.add_data(data, None, true, true).unwrap();
        }

        chunk_end
    } else {
        entry_ns.into()
    };

    engine
        .run(Some(start_ns), Some(expiration_ns), None, streaming)
        .unwrap();
    if streaming {
        engine.end().unwrap();
    }

    assert_eq!(
        expiration_fill_price(&engine, venue, itm_id),
        Price::from("7.62")
    );
    assert_eq!(
        expiration_fill_price(&engine, venue, otm_id),
        Price::from("0.00")
    );
    let cache = engine.kernel().cache.borrow();
    assert!(
        cache
            .positions_open(None, None, None, None, None)
            .is_empty()
    );

    for (id, realized_pnl) in [(itm_id, "233 USD"), (otm_id, "-55 USD")] {
        let closed = cache.positions_closed(None, Some(&id), None, None, None);
        assert_eq!(closed.len(), 1);
        let position = &closed[0];
        assert_eq!(position.quantity, Quantity::zero(0));
        assert_eq!(position.peak_qty, Quantity::from(1));
        assert_eq!(position.quote_currency, Currency::USD());
        assert_eq!(position.settlement_currency, Currency::USD());
        assert_eq!(position.realized_pnl, Some(Money::from(realized_pnl)));
    }

    assert_eq!(
        account_total(&engine, "OPRA", Currency::USD()),
        Some(Money::from("1000178 USD"))
    );
}

fn expiration_fill_price(
    engine: &BacktestEngine,
    venue: Venue,
    instrument_id: InstrumentId,
) -> Price {
    let cache = engine.kernel().cache.borrow();
    let closed_orders = cache.orders_closed(Some(&venue), Some(&instrument_id), None, None, None);
    let expiration_fill = closed_orders
        .iter()
        .find_map(|order| match order.last_event() {
            OrderEventAny::Filled(fill)
                if fill.client_order_id.as_str().starts_with("EXPIRATION-") =>
            {
                Some(fill.clone())
            }
            _ => None,
        })
        .expect("expected expiration fill");

    expiration_fill.last_px
}

#[rstest]
#[case::lower("1")]
#[case::equal("1.000")]
fn test_strategy_order_representable_quantity_precision(
    #[case] quantity: &str,
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(SnapshotNettingFlip::new(
            instrument_id,
            Quantity::from(quantity),
        ))
        .unwrap();
    engine
        .add_data(
            vec![
                quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
                quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
                quote(instrument_id, "1000.00", "1001.00", 3_000_000_000),
            ],
            None,
            true,
            true,
        )
        .unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let orders = cache.orders(None, Some(&instrument_id), None, None, None);
    assert_eq!(orders.len(), 1);
    let order = &orders[0];
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.quantity().as_decimal(), Decimal::ONE);
    assert_eq!(order.filled_qty().as_decimal(), Decimal::ONE);
    assert_eq!(order.leaves_qty().as_decimal(), Decimal::ZERO);
    let OrderEventAny::Filled(fill) = order.last_event() else {
        panic!("Expected fill");
    };
    assert_eq!(fill.last_qty.as_decimal(), Decimal::ONE);
    assert_eq!(fill.last_px.as_decimal(), Decimal::from(1001));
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

#[rstest]
fn test_run_with_strategy(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    engine.add_strategy(EmptyStrategy::new()).unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1000.50", "1000.60", 2_000_000_000),
        quote(instrument_id, "1001.00", "1001.10", 3_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    let result = engine.run(None, None, None, false);
    assert!(result.is_ok());

    let bt_result = engine.get_result();
    assert_eq!(bt_result.iterations, 3);
    assert_eq!(bt_result.total_orders, 0);
}

#[rstest]
#[case(false)]
#[case(true)]
fn test_run_propagates_strategy_start_failure(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] fail_dispatch: bool,
) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(FailingStartStrategy::new(fail_dispatch))
        .unwrap();
    engine
        .add_data(
            vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)],
            None,
            true,
            true,
        )
        .unwrap();

    let err = engine
        .run(None, None, None, false)
        .expect_err("strategy start should fail");
    let trader_stopped = engine.kernel().trader.borrow().is_stopped();
    let data_queue_empty = nautilus_common::runner::data_cmd_queue_is_empty();
    let data_command_count = engine.kernel().data_engine.borrow().command_count();
    let dispatch_error = callback_failure();
    engine.dispose();

    assert!(
        err.to_string()
            .contains("simulated backtest strategy start failure"),
        "unexpected error: {err:#}"
    );
    assert!(trader_stopped);
    assert_eq!(
        err.to_string().matches("Callback dispatch failed:").count(),
        usize::from(fail_dispatch)
    );
    assert_eq!(
        err.to_string().contains("Callback publication unwound"),
        fail_dispatch
    );
    assert_eq!(dispatch_error, None);
    assert!(data_queue_empty);
    assert_eq!(data_command_count, 0);
    assert!(engine.kernel().trader.borrow().is_disposed());
    assert_eq!(engine.kernel().trader.borrow().component_count(), 0);
}

#[rstest]
#[case::run("run", false)]
#[case::end("end", false)]
#[case::reset("reset", false)]
#[case::deferred_stop("end", true)]
fn test_latched_callback_failure_stops_backtest(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] operation: &str,
    #[case] stop_trader: bool,
) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    engine.add_instrument(&instrument).unwrap();
    let mut strategy = EmptyStrategy::new();
    strategy.core.config.manage_stop = true;
    let strategy_id = strategy.actor_id().inner();
    engine.add_strategy(strategy).unwrap();
    engine
        .add_data(
            vec![quote(instrument.id(), "1000.00", "1000.10", 1_000_000_000)],
            None,
            true,
            true,
        )
        .unwrap();
    engine.run(None, None, None, true).unwrap();
    assert!(engine.kernel().trader.borrow().is_running());

    if stop_trader {
        engine.kernel_mut().stop_trader();
        assert!(engine.kernel().trader.borrow().is_stopped());
        let strategy = try_get_actor_unchecked::<EmptyStrategy>(&strategy_id).unwrap();
        assert!(strategy.is_exiting());
        assert_eq!(strategy.clock_rc().borrow().timer_count(), 1);
    }

    latch_callback_failure();

    let error = match operation {
        "run" => engine.run(None, None, None, true),
        "end" => engine.end(),
        "reset" => engine.reset(),
        _ => unreachable!(),
    }
    .unwrap_err();

    let trader_running = engine.kernel().trader.borrow().is_running();
    let dispatch_error = callback_failure();
    let data_queue_empty = nautilus_common::runner::data_cmd_queue_is_empty();
    let trading_queue_empty = nautilus_common::runner::trading_cmd_queue_is_empty();

    {
        let strategy = try_get_actor_unchecked::<EmptyStrategy>(&strategy_id).unwrap();

        let state = if operation == "reset" {
            ComponentState::Ready
        } else {
            ComponentState::Stopped
        };

        assert_eq!(strategy.state(), state);
        assert!(!strategy.is_exiting());
        assert!(strategy.clock_rc().borrow().timer_names().is_empty());
    }

    engine.dispose();

    assert_eq!(
        error.downcast_ref::<CallbackDispatchError>(),
        Some(&CallbackDispatchError::DeliveryUnwound)
    );
    assert!(!trader_running);
    assert_eq!(dispatch_error, None);
    assert!(data_queue_empty);
    assert!(trading_queue_empty);
}

#[rstest]
#[case::reset_during_market_exit(false)]
#[case::dispose_after_deferred_stop(true)]
fn test_panic_cleanup_cancels_managed_market_exit(#[case] deferred_stop: bool) {
    let mut engine = create_engine();
    let mut strategy = EmptyStrategy::new();
    strategy.core.config.manage_stop = true;
    let id = strategy.actor_id().inner();
    engine.add_strategy(strategy).unwrap();
    engine.run(None, Some(2.into()), None, true).unwrap();
    if deferred_stop {
        engine.kernel_mut().stop_trader();
        assert!(engine.kernel().trader.borrow().is_stopped());
    } else {
        ActorEntry::<EmptyStrategy>::find(&id)
            .unwrap()
            .step(|strategy| strategy.market_exit())
            .unwrap()
            .unwrap();
    }

    {
        let strategy = try_get_actor_unchecked::<EmptyStrategy>(&id).unwrap();
        assert!(strategy.is_running());
        assert!(strategy.is_exiting());
        assert_eq!(strategy.clock_rc().borrow().timer_count(), 1);
    }

    let timer = TimeEventCallback::RustLocal(Rc::new(|_| panic!("timer panic")));
    engine
        .kernel()
        .clock
        .borrow_mut()
        .set_time_alert_ns("panic", 1.into(), Some(timer), None)
        .unwrap();

    let panic =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.end())).unwrap_err();

    assert_eq!(panic.downcast_ref::<&str>(), Some(&"timer panic"));

    if !deferred_stop {
        engine.reset().unwrap();
        engine.run(None, None, None, true).unwrap();
        let strategy = try_get_actor_unchecked::<EmptyStrategy>(&id).unwrap();
        assert!(strategy.is_running());
        assert!(!strategy.is_exiting());
        assert!(strategy.clock_rc().borrow().timer_names().is_empty());
        let strategy_id = strategy.strategy_id().unwrap();
        drop(strategy);
        engine
            .kernel()
            .trader
            .borrow_mut()
            .remove_strategy(&strategy_id)
            .unwrap();
    }

    engine.dispose();
    assert!(engine.kernel().trader.borrow().is_disposed());
    assert!(try_get_actor_unchecked::<EmptyStrategy>(&id).is_none());
}

#[rstest]
fn test_reset_after_panic_discards_gtd_expiry_before_order_id_reuse(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    let mut strategy = EmptyStrategy::new();
    strategy.core.config.manage_gtd_expiry = true;
    let strategy_id = strategy.actor_id().inner();
    engine.add_strategy(strategy).unwrap();
    let entry = ActorEntry::<EmptyStrategy>::find(&strategy_id).unwrap();
    let id = ClientOrderId::from("REUSED-001");

    let submit = |tif: TimeInForce, expiry: Option<UnixNanos>| {
        entry
            .step(|strategy| {
                let order = strategy
                    .order()
                    .limit()
                    .instrument_id(instrument_id)
                    .order_side(OrderSide::Buy)
                    .quantity(Quantity::from("1.000"))
                    .price(Price::from("900.00"))
                    .time_in_force(tif)
                    .maybe_expire_time(expiry)
                    .client_order_id(id)
                    .call();
                strategy.submit_order(order, None, None, None)
            })
            .unwrap()
            .unwrap();
    };

    engine
        .add_data(
            vec![quote(instrument_id, "1000.00", "1000.10", 1)],
            None,
            true,
            true,
        )
        .unwrap();
    engine.run(None, Some(4.into()), None, true).unwrap();
    submit(TimeInForce::Gtd, Some(10.into()));
    assert!(entry.step(|s| s.has_gtd_expiry_timer(&id)).unwrap());
    let stale_alerts = Rc::new(Cell::new(0));
    let fired = stale_alerts.clone();
    let alert = TimeEventCallback::RustLocal(Rc::new(move |_| fired.set(fired.get() + 1)));
    entry
        .step(|strategy| {
            strategy
                .clock_mut()
                .set_time_alert_ns("sibling", 11.into(), Some(alert.clone()), None)
        })
        .unwrap()
        .unwrap();

    engine
        .kernel()
        .clock
        .borrow_mut()
        .set_time_alert_ns("host", 11.into(), Some(alert), None)
        .unwrap();
    let timer = TimeEventCallback::RustLocal(Rc::new(|_| panic!("before expiry")));
    engine
        .kernel()
        .clock
        .borrow_mut()
        .set_time_alert_ns("panic", 3.into(), Some(timer), None)
        .unwrap();

    let panic =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.end())).unwrap_err();
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"before expiry"));
    engine.reset().unwrap();
    assert!(!entry.step(|s| s.has_gtd_expiry_timer(&id)).unwrap());
    engine.run(None, None, None, true).unwrap();
    submit(TimeInForce::Gtc, None);
    engine.clear_data();
    engine
        .add_data(
            vec![quote(instrument_id, "1000.00", "1000.10", 12)],
            None,
            true,
            true,
        )
        .unwrap();
    engine.run(None, None, None, true).unwrap();

    {
        let cache = engine.kernel().cache.borrow();
        let replacement = cache.order(&id).unwrap();
        assert_eq!(replacement.time_in_force(), TimeInForce::Gtc);
        assert_eq!(replacement.status(), OrderStatus::Accepted);
    }

    assert_eq!(stale_alerts.get(), 0);
    engine.dispose();
}

#[rstest]
fn test_timer_callback_failure_prevents_later_work(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    engine.add_instrument(&instrument).unwrap();
    engine.add_strategy(EmptyStrategy::new()).unwrap();
    engine
        .add_data(
            vec![quote(instrument.id(), "1000.00", "1000.10", 1_000_000_000)],
            None,
            true,
            true,
        )
        .unwrap();
    engine.run(None, None, None, true).unwrap();
    engine.clear_data();
    engine
        .add_data(
            vec![quote(instrument.id(), "1001.00", "1001.10", 2_000_000_000)],
            None,
            true,
            true,
        )
        .unwrap();
    let fired = Rc::new(RefCell::new(Vec::new()));

    for (name, timestamp, fail) in [
        ("failure", 1_500_000_000, true),
        ("later", 1_500_000_000, false),
    ] {
        let fired = fired.clone();
        let callback = TimeEventCallback::RustLocal(Rc::new(move |_| {
            fired.borrow_mut().push(name);

            if fail {
                latch_publication_failure();
            }
        }));
        engine
            .kernel()
            .clock
            .borrow_mut()
            .set_time_alert_ns(name, timestamp.into(), Some(callback), None)
            .unwrap();
    }

    let error = engine
        .run(Some(UnixNanos::from(1_000_000_000)), None, None, true)
        .unwrap_err();
    let timestamp = engine.kernel().clock.borrow().timestamp_ns();
    let data_count = engine.kernel().data_engine.borrow().data_count();
    let trader_stopped = engine.kernel().trader.borrow().is_stopped();
    let dispatch_error = callback_failure();
    engine.dispose();

    assert_eq!(
        error.downcast_ref::<CallbackDispatchError>(),
        Some(&CallbackDispatchError::PublicationUnwound)
    );
    assert_eq!(*fired.borrow(), ["failure"]);
    assert_eq!(timestamp, UnixNanos::from(1_500_000_000));
    assert_eq!(data_count, 2);
    assert!(trader_stopped);
    assert_eq!(dispatch_error, None);
}

fn latch_callback_failure() {
    struct DrainOnDrop;

    impl Drop for DrainOnDrop {
        fn drop(&mut self) {
            assert_eq!(drain_callbacks(1), Ok(false));
        }
    }

    let result = std::panic::catch_unwind(|| {
        let _drain = DrainOnDrop;
        panic!("simulated callback unwind");
    });

    assert!(result.is_err());
    assert_eq!(
        callback_failure(),
        Some(CallbackDispatchError::DeliveryUnwound)
    );
}

// A timer callback runs inside a publication scope, which defers a drain
fn latch_publication_failure() {
    msgbus::subscribe_any(
        "callback.failure".into(),
        ShareableMessageHandler::from_any(|_: &dyn Any| panic!("simulated subscriber failure")),
        None,
    );
    let result = std::panic::catch_unwind(|| msgbus::publish_any("callback.failure".into(), &0));

    assert!(result.is_err());
    assert_eq!(
        callback_failure(),
        Some(CallbackDispatchError::PublicationUnwound)
    );
}

#[rstest]
fn test_run_with_start_end_bounds(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let base: u64 = 1_000_000_000_000_000_000; // 1e18 ns
    let quotes = vec![
        quote(instrument_id, "1000.00", "1000.10", base),
        quote(instrument_id, "1000.50", "1000.60", base + 1_000_000_000),
        quote(instrument_id, "1001.00", "1001.10", base + 2_000_000_000),
        quote(instrument_id, "1001.50", "1001.60", base + 3_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    // Only process quotes at t=base+1s and t=base+2s (skip first and last)
    let result = engine.run(
        Some((base + 1_000_000_000).into()),
        Some((base + 2_000_000_000).into()),
        None,
        false,
    );
    assert!(result.is_ok());

    let bt_result = engine.get_result();
    assert_eq!(bt_result.iterations, 2);
}

#[rstest]
fn test_reset_preserves_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1000.50", "1000.60", 2_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    // First run
    engine.run(None, None, None, false).unwrap();
    let result1 = engine.get_result();
    assert_eq!(result1.iterations, 2);

    // Reset and run again - data should persist
    engine.reset().unwrap();

    engine.add_strategy(EmptyStrategy::new()).unwrap();
    engine.run(None, None, None, false).unwrap();
    let result2 = engine.get_result();
    assert_eq!(result2.iterations, 2);
}

#[rstest]
fn test_clear_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)];
    engine.add_data(quotes, None, true, true).unwrap();
    engine.clear_data();

    engine.run(None, None, None, false).unwrap();
    let result = engine.get_result();
    assert_eq!(result.iterations, 0);
}

#[rstest]
fn test_ema_cross_strategy_generates_orders(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    engine
        .add_strategy(EmaCross::new(
            instrument_id,
            Quantity::from("0.100"),
            10,
            20,
        ))
        .unwrap();

    // Generate price series with clear trend changes to trigger EMA crossovers.
    // Phase 1: Flat at 1000 (25 ticks) - both EMAs initialize and converge
    // Phase 2: Ramp up to 1200 (40 ticks) - fast EMA crosses above slow → BUY
    // Phase 3: Ramp down to 800 (80 ticks) - fast EMA crosses below slow → SELL
    // Phase 4: Ramp up to 1000 (40 ticks) - fast crosses above again → BUY
    let spread = 0.10;
    let mut quotes = Vec::new();
    let base_ts: u64 = 1_000_000_000;
    let interval: u64 = 1_000_000_000;
    let mut tick: u64 = 0;

    let add_quote = |quotes: &mut Vec<Data>, mid: f64, tick: &mut u64| {
        let bid = format!("{:.2}", mid - spread / 2.0);
        let ask = format!("{:.2}", mid + spread / 2.0);
        quotes.push(quote(instrument_id, &bid, &ask, base_ts + *tick * interval));
        *tick += 1;
    };

    // Phase 1: Flat
    for _ in 0..25 {
        add_quote(&mut quotes, 1000.0, &mut tick);
    }

    // Phase 2: Ramp up
    for i in 0..40 {
        add_quote(&mut quotes, 1000.0 + (i as f64 * 5.0), &mut tick);
    }

    // Phase 3: Ramp down
    for i in 0..80 {
        add_quote(&mut quotes, 1195.0 - (i as f64 * 5.0), &mut tick);
    }

    // Phase 4: Ramp up
    for i in 0..40 {
        add_quote(&mut quotes, 800.0 + (i as f64 * 5.0), &mut tick);
    }

    let total_quotes = quotes.len();
    engine.add_data(quotes, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let bt_result = engine.get_result();
    assert_eq!(bt_result.iterations, total_quotes);
    assert!(
        bt_result.total_orders >= 2,
        "Expected at least 2 orders (buy + sell crossovers), was {}",
        bt_result.total_orders
    );
    assert!(
        bt_result.total_positions > 0,
        "Expected positions from filled orders"
    );
}

fn engine_with_unfinished_twap(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    on_stop: bool,
) -> (BacktestEngine, InstrumentId, ExecAlgorithmId) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let algorithm_id = ExecAlgorithmId::from("TWAP-001");
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_exec_algorithm(TwapAlgorithm::new(TwapAlgorithmConfig {
            exec_algorithm_id: Some(algorithm_id),
            ..Default::default()
        }))
        .unwrap();

    let mut strategy =
        TwapOrderStrategy::new(instrument_id, algorithm_id, Quantity::from("0.100"), 4);
    strategy.submit_on_stop = on_stop;
    engine.add_strategy(strategy).unwrap();
    engine
        .add_data(
            vec![quote(instrument_id, "1000.00", "1000.00", 1_000_000_000)],
            None,
            true,
            true,
        )
        .unwrap();

    (engine, instrument_id, algorithm_id)
}

#[rstest]
fn test_reset_after_panic_with_unfinished_twap(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let (mut engine, _, _) = engine_with_unfinished_twap(crypto_perpetual_ethusdt, false);
    engine
        .run(None, Some(1_000_000_002.into()), None, true)
        .unwrap();
    let timer = TimeEventCallback::RustLocal(Rc::new(|_| panic!("timer panic")));
    engine
        .kernel()
        .clock
        .borrow_mut()
        .set_time_alert_ns("panic", 1_000_000_001.into(), Some(timer), None)
        .unwrap();
    let panic =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.end())).unwrap_err();
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"timer panic"));
    engine.reset().unwrap();
    engine.run(None, None, None, true).unwrap();
    assert_eq!(engine.get_result().iterations, 1);
}

#[rstest]
#[case::normal(true, false)]
#[case::already_stopped(false, false)]
#[case::startup_abort(true, true)]
fn test_shutdown_reports_unfinished_twap(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] on_stop: bool,
    #[case] abort: bool,
) {
    let (mut engine, instrument_id, algorithm_id) =
        engine_with_unfinished_twap(crypto_perpetual_ethusdt, on_stop);
    engine.run(None, None, None, true).unwrap();
    let error = if abort {
        engine
            .kernel_mut()
            .stop_trader_after_start_failure()
            .unwrap_err()
    } else {
        if !on_stop {
            nautilus_common::component::stop_component(&algorithm_id.inner()).unwrap();
        }

        engine.end().unwrap_err()
    };

    let prefix = if abort {
        "Failed to stop one or more trader components after startup failure"
    } else {
        "Failed to stop trader components"
    };

    let cache = engine.kernel().cache.borrow();
    let orders = cache.orders(None, Some(&instrument_id), None, None, None);
    assert_eq!(orders.len(), 2);
    let primary = orders
        .iter()
        .find(|o| o.exec_spawn_id() == Some(o.client_order_id()))
        .unwrap();
    assert_eq!(primary.quantity(), Quantity::from("0.075"));
    assert_eq!(primary.status(), OrderStatus::Initialized);
    assert_eq!(
        error.to_string(),
        format!(
            "{prefix}: execution algorithm TWAP-001: Unfinished TWAP schedules: {} remaining quantity=0.075",
            primary.client_order_id()
        )
    );
    let child = orders
        .iter()
        .find(|o| o.client_order_id() != primary.client_order_id())
        .unwrap();
    assert_eq!(child.exec_spawn_id(), Some(primary.client_order_id()));
    assert_eq!(child.quantity(), Quantity::from("0.025"));

    if !abort {
        assert_eq!(child.status(), OrderStatus::Filled);
    }

    assert_eq!(
        nautilus_common::component::component_state(&algorithm_id.inner()).unwrap(),
        ComponentState::Stopped
    );
}

#[rstest]
fn test_twap_exec_algorithm_routes_and_slices_order(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let exec_algorithm_id = ExecAlgorithmId::from("TWAP-001");
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_exec_algorithm(TwapAlgorithm::new(TwapAlgorithmConfig {
            exec_algorithm_id: Some(exec_algorithm_id),
            ..Default::default()
        }))
        .unwrap();
    engine
        .add_strategy(TwapOrderStrategy::new(
            instrument_id,
            exec_algorithm_id,
            Quantity::from("0.100"),
            4,
        ))
        .unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1000.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1000.00", 2_000_000_000),
        quote(instrument_id, "1000.00", "1000.00", 3_000_000_000),
        quote(instrument_id, "1000.00", "1000.00", 4_000_000_000),
        quote(instrument_id, "1000.00", "1000.00", 5_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let result = engine.get_result();
    assert_eq!(result.iterations, 5);
    assert_eq!(result.total_orders, 4);
    assert_eq!(result.total_positions, 1);
    assert_eq!(result.elapsed_time_secs, 4.0);
    assert_eq!(result.backtest_start, Some(UnixNanos::from(1_000_000_000)));
    assert_eq!(result.backtest_end, Some(UnixNanos::from(5_000_000_000)));

    let cache = engine.kernel().cache.borrow();
    let orders = cache.orders(None, Some(&instrument_id), None, None, None);
    let primary_orders: Vec<_> = orders
        .iter()
        .filter(|order| order.exec_spawn_id() == Some(order.client_order_id()))
        .collect();
    let spawned_orders: Vec<_> = orders
        .iter()
        .filter(|order| order.exec_spawn_id() != Some(order.client_order_id()))
        .collect();

    assert_eq!(primary_orders.len(), 1);
    assert_eq!(spawned_orders.len(), 3);
    assert!(
        orders
            .iter()
            .all(|order| order.quantity() == Quantity::from("0.025"))
    );
    assert!(
        orders
            .iter()
            .all(|order| order.status() == OrderStatus::Filled)
    );
    assert!(
        orders
            .iter()
            .all(|order| order.exec_algorithm_id() == Some(exec_algorithm_id))
    );
    assert_eq!(
        orders
            .iter()
            .flat_map(|order| order.events())
            .filter(|event| matches!(event, OrderEventAny::Filled(_)))
            .count(),
        4
    );

    let primary = primary_orders[0];
    assert_eq!(primary.exec_spawn_id(), Some(primary.client_order_id()));
    assert!(
        spawned_orders
            .iter()
            .all(|order| order.exec_spawn_id() == Some(primary.client_order_id()))
    );
    assert_eq!(
        primary.quantity().as_decimal()
            + spawned_orders
                .iter()
                .map(|order| order.quantity().as_decimal())
                .sum::<Decimal>(),
        Decimal::new(1, 1)
    );

    let mut fill_times: Vec<_> = orders.iter().map(|order| order.ts_last()).collect();
    fill_times.sort_unstable();
    assert_eq!(
        fill_times,
        vec![
            UnixNanos::from(1_000_000_000),
            UnixNanos::from(2_000_000_000),
            UnixNanos::from(3_000_000_000),
            UnixNanos::from(4_000_000_000),
        ]
    );
    assert!(
        cache
            .orders_open(None, Some(&instrument_id), None, None, None)
            .is_empty()
    );
    let positions = cache.positions_open(None, Some(&instrument_id), None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from("0.100"));
    assert_eq!(positions[0].event_count(), 4);
    assert_eq!(
        positions[0]
            .unrealized_pnl(Price::from("1000.00"))
            .unwrap()
            .as_decimal(),
        Decimal::ZERO
    );
    assert!(
        cache
            .positions_closed(None, Some(&instrument_id), None, None, None)
            .is_empty()
    );
}

#[rstest]
fn test_twap_final_slice_passes_risk_engine_min_quantity(
    mut crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    crypto_perpetual_ethusdt.min_quantity = Some(Quantity::from("0.5"));
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let exec_algorithm_id = ExecAlgorithmId::from("TWAP-001");
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_exec_algorithm(TwapAlgorithm::new(TwapAlgorithmConfig {
            exec_algorithm_id: Some(exec_algorithm_id),
            ..Default::default()
        }))
        .unwrap();

    engine
        .add_strategy(TwapOrderStrategy::new(
            instrument_id,
            exec_algorithm_id,
            Quantity::from("1.501"),
            3,
        ))
        .unwrap();

    let quotes = (1..=4)
        .map(|secs| quote(instrument_id, "1000.00", "1000.00", secs * 1_000_000_000))
        .collect();
    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let orders = cache.orders(None, Some(&instrument_id), None, None, None);
    let (primary_orders, mut spawned_orders): (Vec<_>, Vec<_>) = orders
        .iter()
        .partition(|order| order.exec_spawn_id() == Some(order.client_order_id()));
    spawned_orders.sort_by_key(|order| order.client_order_id());
    let spawned_quantities: Vec<_> = spawned_orders
        .iter()
        .map(|order| order.quantity())
        .collect();
    let filled_total: Decimal = orders
        .iter()
        .map(|order| order.filled_qty().as_decimal())
        .sum();

    assert_eq!(primary_orders.len(), 1);
    assert_eq!(primary_orders[0].quantity(), Quantity::from("0.501"));
    assert_eq!(
        spawned_quantities,
        vec![Quantity::from("0.500"), Quantity::from("0.500")]
    );
    assert!(
        orders
            .iter()
            .all(|order| order.status() == OrderStatus::Filled)
    );
    assert_eq!(filled_total, dec!(1.501));
}

struct ShutdownOnTick {
    core: StrategyCore,
    instrument_id: InstrumentId,
    shutdown_after: usize,
    tick_count: usize,
}

impl ShutdownOnTick {
    fn new(instrument_id: InstrumentId, shutdown_after: usize) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("SHUTDOWN-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            shutdown_after,
            tick_count: 0,
        }
    }
}

nautilus_strategy!(ShutdownOnTick);

impl Debug for ShutdownOnTick {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(ShutdownOnTick)).finish()
    }
}

impl DataActor for ShutdownOnTick {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        self.tick_count += 1;
        if self.tick_count == self.shutdown_after {
            self.shutdown_system(Some("shutdown on tick".to_string()));
        }
        Ok(())
    }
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

const SKIPPED_PRECISION_MISMATCH: &str = "execution.skipped_precision_mismatch";
const REPEATED_END_MARKER: &str = "Calling end after streaming shutdown";

fn engine_with_perpetual(instrument: CryptoPerpetual) -> BacktestEngine {
    let mut engine = create_engine();
    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(instrument))
        .unwrap();
    engine
}

fn skipped_precision_mismatch(engine: &BacktestEngine) -> Option<String> {
    engine
        .get_result()
        .summary
        .get(SKIPPED_PRECISION_MISMATCH)
        .cloned()
}

fn assert_canonical_omits_skipped_precision_mismatch(engine: &BacktestEngine) {
    let canonical = engine.get_canonical_result().unwrap();
    assert!(
        canonical.as_value()["summary"]
            .get(SKIPPED_PRECISION_MISMATCH)
            .is_none()
    );
}

#[rstest]
fn test_skipped_precision_mismatch_counts_each_event(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let id = crypto_perpetual_ethusdt.id;
    let mut engine = engine_with_perpetual(crypto_perpetual_ethusdt.clone());

    let mut updated = crypto_perpetual_ethusdt;
    updated.price_precision = 1;
    updated.price_increment = Price::from("0.1");
    updated.ts_event = 6.into();
    updated.ts_init = 6.into();
    let bar = |bar_type: &str, volume: &str, ts: u64| {
        let price = Price::from("1000.00");
        Data::Bar(Bar::new(
            BarType::from(bar_type),
            price,
            price,
            price,
            price,
            Quantity::from(volume),
            ts.into(),
            ts.into(),
        ))
    };
    let data = vec![
        bar("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL", "10.0", 1),
        quote_with_size(id, "1000.0", "1001.0", "1.0", 2),
        trade(id, "1000.00", "1.0", 3),
        // The fourth consecutive rejection is skipped without a warning
        quote(id, "1000.0", "1001.0", 4),
        bar("ETHUSDT-PERP.BINANCE-1-MINUTE-MARK-EXTERNAL", "10.000", 5),
        InstrumentAny::CryptoPerpetual(updated).into(),
        quote(id, "1000.0", "1001.0", 7),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    assert_eq!(skipped_precision_mismatch(&engine).as_deref(), Some("4"));
    assert_canonical_omits_skipped_precision_mismatch(&engine);
}

#[rstest]
#[case::matching_size("1.000", None)]
#[case::mismatched_size("1.0", Some("1"))]
fn test_skipped_precision_mismatch_for_stale_trade(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] size: &str,
    #[case] expected: Option<&str>,
) {
    let id = crypto_perpetual_ethusdt.id;
    let mut engine = engine_with_perpetual(crypto_perpetual_ethusdt);
    // The trade arrives after a newer quote, so only a precision rejection counts
    let late_trade = TradeTick::new(
        id,
        Price::from("1000.00"),
        Quantity::from(size),
        AggressorSide::NoAggressor,
        TradeId::from("T-001"),
        1.into(),
        3.into(),
    );
    let data = vec![quote(id, "1000.00", "1001.00", 2), Data::Trade(late_trade)];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    assert_eq!(skipped_precision_mismatch(&engine).as_deref(), expected);
}

#[rstest]
fn test_skipped_precision_mismatch_post_run_warning() {
    // The logger is process-wide, so the runs log in an isolated child process
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "backtest_engine::skipped_precision_mismatch_warning_child",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let (before_end, after_end) = stdout.split_once(REPEATED_END_MARKER).unwrap();
    let warnings: Vec<&str> = before_end
        .lines()
        .filter(|line| line.contains(SKIPPED_PRECISION_MISMATCH))
        .collect();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings.iter().all(|line| line.contains("[WARN]")));
    assert!(warnings[0].contains("Skipped 4 market data events"));
    assert!(warnings[1].contains("Skipped 1 market data events"));
    assert!(!after_end.contains(SKIPPED_PRECISION_MISMATCH));
}

#[rstest]
#[ignore = "runs only in an isolated child process"]
fn skipped_precision_mismatch_warning_child(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let id = crypto_perpetual_ethusdt.id;
    let mut engine = engine_with_perpetual(crypto_perpetual_ethusdt);
    // The valid quote ends the consecutive streak, the warning still reports the total
    let mut data: Vec<Data> = (1..=4)
        .map(|ts| quote(id, "1000.0", "1001.0", ts))
        .collect();
    data.push(quote(id, "1000.00", "1001.00", 5));
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();
    assert_eq!(skipped_precision_mismatch(&engine).as_deref(), Some("4"));

    // Ending again after a streaming shutdown repeats neither the count nor the warning
    engine.reset().unwrap();
    engine.clear_data();
    engine.add_strategy(ShutdownOnTick::new(id, 2)).unwrap();
    let data = vec![
        quote(id, "1000.0", "1001.0", 1),
        quote(id, "1000.00", "1001.00", 2),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, true).unwrap();
    assert!(engine.run_finished().is_some());
    engine.clear_data();
    log::info!("{REPEATED_END_MARKER}");
    engine.end().unwrap();
    assert_eq!(skipped_precision_mismatch(&engine).as_deref(), Some("1"));
    assert_canonical_omits_skipped_precision_mismatch(&engine);
}

#[rstest]
fn test_skipped_precision_mismatch_across_venues_and_batches(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let mut engine = create_engine();
    let venue = Venue::from("OKX");
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USDT")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    let other_venue = perpetual_with_venue(&crypto_perpetual_ethusdt, venue);
    let mut other_symbol = crypto_perpetual_ethusdt.clone();
    other_symbol.id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    let ids = [crypto_perpetual_ethusdt.id, other_symbol.id, other_venue.id];
    for instrument in [crypto_perpetual_ethusdt, other_symbol, other_venue] {
        engine
            .add_instrument(&InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();
    }

    let first = vec![
        quote(ids[0], "1000.0", "1001.0", 1),
        quote(ids[1], "1000.0", "1001.0", 2),
    ];
    engine.add_data(first, None, true, true).unwrap();
    engine.run(None, None, None, true).unwrap();
    engine.clear_data();
    let second = vec![
        quote(ids[2], "1000.0", "1001.0", 3),
        quote(ids[0], "1000.00", "1001.00", 4),
    ];
    engine.add_data(second, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    assert_eq!(skipped_precision_mismatch(&engine).as_deref(), Some("3"));
}

#[rstest]
fn test_streaming_mode_processes_data_in_batches(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    engine.add_strategy(EmptyStrategy::new()).unwrap();

    // Batch 1: first 3 quotes
    let batch1 = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1001.00", "1001.10", 2_000_000_000),
        quote(instrument_id, "1002.00", "1002.10", 3_000_000_000),
    ];
    engine.add_data(batch1, None, true, true).unwrap();
    engine.run(None, None, None, true).unwrap(); // streaming=true

    let result1 = engine.get_result();
    assert_eq!(result1.iterations, 3);

    // Batch 2: next 2 quotes, clear old data first
    engine.clear_data();
    let batch2 = vec![
        quote(instrument_id, "1003.00", "1003.10", 4_000_000_000),
        quote(instrument_id, "1004.00", "1004.10", 5_000_000_000),
    ];
    engine.add_data(batch2, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap(); // streaming=false, finalizes

    let result2 = engine.get_result();
    assert_eq!(result2.iterations, 5); // Total across both batches
}

#[rstest]
fn test_streaming_resumes_after_batch_before_start(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    engine.add_strategy(EmptyStrategy::new()).unwrap();
    engine
        .add_data(
            vec![quote(instrument_id, "1000.00", "1000.10", 1)],
            None,
            true,
            true,
        )
        .unwrap();

    let start = Some(UnixNanos::from(10));
    let end = Some(UnixNanos::from(40));
    engine.run(start, end, None, true).unwrap();
    let run_id = engine.run_id().unwrap();
    assert_eq!(engine.get_result().iterations, 0);
    assert!(engine.kernel().trader.borrow().is_running());

    engine.clear_data();
    engine
        .add_data(
            vec![
                quote(instrument_id, "1001.00", "1001.10", 20),
                quote(instrument_id, "1002.00", "1002.10", 30),
            ],
            None,
            true,
            true,
        )
        .unwrap();
    engine.run(start, end, None, true).unwrap();

    assert_eq!(engine.get_result().iterations, 2);
    assert_eq!(engine.run_id(), Some(run_id));
    assert!(engine.kernel().trader.borrow().is_running());

    engine.end().unwrap();
    assert_eq!(engine.run_id(), Some(run_id));
    assert!(!engine.kernel().trader.borrow().is_running());
}

#[rstest]
fn test_streaming_windows_retain_first_item_past_end() {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let first = stub_custom_data(1, 1, None, None);
    let data_type = first.data_type.clone();
    let received = Rc::new(RefCell::new(Vec::new()));
    engine
        .add_actor(CustomDataRecorder::new(data_type, Rc::clone(&received)))
        .unwrap();
    engine
        .add_data(
            vec![
                Data::Custom(first),
                Data::Custom(stub_custom_data(2, 2, None, None)),
                Data::Custom(stub_custom_data(3, 3, None, None)),
            ],
            None,
            true,
            true,
        )
        .unwrap();

    engine
        .run(None, Some(UnixNanos::from(2)), None, true)
        .unwrap();
    assert_eq!(*received.borrow(), vec![1, 2]);

    engine
        .run(None, Some(UnixNanos::from(3)), None, true)
        .unwrap();
    assert_eq!(*received.borrow(), vec![1, 2, 3]);
}

#[rstest]
fn test_multiple_add_data_batches_merged(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    // Add data in two separate batches (the P1 fix scenario)
    let batch1 = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1002.00", "1002.10", 3_000_000_000),
    ];
    let batch2 = vec![
        quote(instrument_id, "1001.00", "1001.10", 2_000_000_000),
        quote(instrument_id, "1003.00", "1003.10", 4_000_000_000),
    ];
    engine.add_data(batch1, None, true, true).unwrap();
    engine.add_data(batch2, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let bt_result = engine.get_result();
    assert_eq!(
        bt_result.iterations, 4,
        "All 4 quotes from both batches should be processed"
    );
}

#[rstest]
fn test_multi_venue_data_routing(crypto_perpetual_ethusdt: CryptoPerpetual) {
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
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(Venue::from("BYBIT"))
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let eth = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let eth_id = eth.id();
    engine.add_instrument(&eth).unwrap();

    let btc = InstrumentAny::CryptoPerpetual(nautilus_model::instruments::stubs::btcusd_bybit());
    let btc_id = btc.id();
    engine.add_instrument(&btc).unwrap();

    // Interleave quotes from both venues (respecting instrument precision)
    // ETHUSDT-PERP.BINANCE: price_prec=2, size_prec=3
    // BTCUSD.BYBIT: price_prec=1, size_prec=0
    let quotes = vec![
        quote(eth_id, "1000.00", "1000.10", 1_000_000_000),
        quote_with_size(btc_id, "50000.5", "50001.0", "1", 2_000_000_000),
        quote(eth_id, "1001.00", "1001.10", 3_000_000_000),
        quote_with_size(btc_id, "50100.5", "50101.0", "1", 4_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let bt_result = engine.get_result();
    assert_eq!(
        bt_result.iterations, 4,
        "All quotes from both venues should be processed"
    );
}

#[rstest]
fn test_strategy_receives_only_subscribed_quotes(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    // Use EMA cross with fast periods so it triggers quickly
    engine
        .add_strategy(EmaCross::new(instrument_id, Quantity::from("0.100"), 3, 5))
        .unwrap();

    // 10 quotes ramping up then 10 down - with 3/5 periods, should trigger quickly
    let mut quotes = Vec::new();
    let base_ts: u64 = 1_000_000_000;
    let interval: u64 = 1_000_000_000;

    // Ramp up
    for i in 0..10_u64 {
        let mid = 1000.0 + (i as f64 * 10.0);
        quotes.push(quote(
            instrument_id,
            &format!("{:.2}", mid - 0.05),
            &format!("{:.2}", mid + 0.05),
            base_ts + i * interval,
        ));
    }

    // Ramp down
    for i in 0..10_u64 {
        let mid = 1090.0 - (i as f64 * 10.0);
        quotes.push(quote(
            instrument_id,
            &format!("{:.2}", mid - 0.05),
            &format!("{:.2}", mid + 0.05),
            base_ts + (10 + i) * interval,
        ));
    }

    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let bt_result = engine.get_result();
    assert_eq!(bt_result.iterations, 20);
    assert!(
        bt_result.total_orders >= 1,
        "Expected at least 1 order from EMA crossover, was {}",
        bt_result.total_orders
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
fn test_start_boundary_skips_earlier_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1001.00", "1001.10", 2_000_000_000),
        quote(instrument_id, "1002.00", "1002.10", 3_000_000_000),
        quote(instrument_id, "1003.00", "1003.10", 4_000_000_000),
        quote(instrument_id, "1004.00", "1004.10", 5_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    // Start at t=3, should skip first 2 quotes
    engine
        .run(Some(3_000_000_000_u64.into()), None, None, false)
        .unwrap();

    let bt_result = engine.get_result();
    assert_eq!(
        bt_result.iterations, 3,
        "Should process only quotes at t=3,4,5"
    );
}

#[rstest]
fn test_end_boundary_stops_before_later_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1001.00", "1001.10", 2_000_000_000),
        quote(instrument_id, "1002.00", "1002.10", 3_000_000_000),
        quote(instrument_id, "1003.00", "1003.10", 4_000_000_000),
        quote(instrument_id, "1004.00", "1004.10", 5_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    // End at t=3, should process only first 3
    engine
        .run(None, Some(3_000_000_000_u64.into()), None, false)
        .unwrap();

    let bt_result = engine.get_result();
    assert_eq!(
        bt_result.iterations, 3,
        "Should process only quotes at t=1,2,3"
    );
}

#[rstest]
fn test_ema_cross_with_batched_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    engine
        .add_strategy(EmaCross::new(instrument_id, Quantity::from("0.100"), 3, 5))
        .unwrap();

    let base_ts: u64 = 1_000_000_000;
    let interval: u64 = 1_000_000_000;

    // Add flat data in one batch
    let flat: Vec<Data> = (0..10_u64)
        .map(|i| quote(instrument_id, "1000.00", "1000.10", base_ts + i * interval))
        .collect();
    engine.add_data(flat, None, true, true).unwrap();

    // Add ramp-up in a separate batch
    let ramp_up: Vec<Data> = (0..15_u64)
        .map(|i| {
            let mid = 1000.0 + (i as f64 * 10.0);
            quote(
                instrument_id,
                &format!("{:.2}", mid - 0.05),
                &format!("{:.2}", mid + 0.05),
                base_ts + (10 + i) * interval,
            )
        })
        .collect();
    engine.add_data(ramp_up, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let bt_result = engine.get_result();
    assert_eq!(bt_result.iterations, 25);
    assert!(
        bt_result.total_orders >= 1,
        "Expected at least 1 order from batched data crossover, was {}",
        bt_result.total_orders
    );
}

// Strategy that submits a stop-loss when its market order fills,
// exercising the engine's settle loop for cascading commands.
struct CascadingStopStrategy {
    core: StrategyCore,
    exec_engine: Rc<RefCell<ExecutionEngine>>,
    instrument_id: InstrumentId,
    trade_size: Quantity,
    entry_submitted: Cell<bool>,
    stop_submitted: Cell<bool>,
    trace: Rc<RefCell<Vec<&'static str>>>,
}

impl CascadingStopStrategy {
    fn new(
        instrument_id: InstrumentId,
        trade_size: Quantity,
        exec_engine: Rc<RefCell<ExecutionEngine>>,
    ) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("CASCADE-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            exec_engine,
            instrument_id,
            trade_size,
            entry_submitted: Cell::new(false),
            stop_submitted: Cell::new(false),
            trace: Rc::default(),
        }
    }
}

nautilus_strategy!(CascadingStopStrategy, {
    fn on_order_initialized(&mut self, event: OrderInitialized) {
        if event.order_type == OrderType::StopMarket {
            self.record_entry("stop initialized");
        }
    }

    fn on_order_filled(&mut self, _event: &OrderFilled) {
        self.record_entry("filled");
        // Submit stop-loss in response to fill (cascading command)
        if !self.stop_submitted.get() {
            self.stop_submitted.set(true);
            let instrument_id = self.instrument_id;
            let trade_size = self.trade_size;
            let order = self
                .order()
                .stop_market()
                .instrument_id(instrument_id)
                .order_side(OrderSide::Sell)
                .quantity(trade_size)
                .trigger_price(Price::from("900.00"))
                .call();
            self.submit_order(order, None, None, None)
                .expect("failed to submit cascading stop loss");
        }
        self.trace.borrow_mut().push("fill returned");
    }

    fn on_position_opened(&mut self, _event: PositionOpened) {
        self.record_entry("opened");
    }
});

impl CascadingStopStrategy {
    fn record_entry(&self, event: &'static str) {
        let entry = ActorEntry::<Self>::find(&self.actor_id().inner()).unwrap();
        assert_eq!(entry.read(|_| ()), Err(ActorAccessError::Busy));
        assert!(self.exec_engine.try_borrow_mut().is_ok());
        assert!(self.cache_rc().try_borrow_mut().is_ok());
        self.trace.borrow_mut().push(event);
    }
}

impl Debug for CascadingStopStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(CascadingStopStrategy)).finish()
    }
}

impl DataActor for CascadingStopStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        if !self.entry_submitted.get() {
            self.entry_submitted.set(true);
            let instrument_id = self.instrument_id;
            let trade_size = self.trade_size;
            let order = self
                .order()
                .market()
                .instrument_id(instrument_id)
                .order_side(OrderSide::Buy)
                .quantity(trade_size)
                .call();
            self.submit_order(order, None, None, None)?;
        }
        Ok(())
    }
}

#[rstest]
fn test_cascading_stop_loss_on_fill_settled_same_tick(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let strategy = CascadingStopStrategy::new(
        instrument_id,
        Quantity::from("1.000"),
        engine.kernel().exec_engine.clone(),
    );

    let trace = strategy.trace.clone();
    engine.add_strategy(strategy).unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.50", "1001.50", 2_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    let result = engine.run(None, None, None, false);
    result.unwrap();

    let bt_result = engine.get_result();

    // Entry market order + cascading stop-loss = 2 orders
    assert_eq!(
        bt_result.total_orders, 2,
        "Expected 2 orders (entry + cascading stop-loss), was {}",
        bt_result.total_orders
    );
    let expected = ["filled", "fill returned", "opened", "stop initialized"];
    assert_eq!(trace.borrow().as_slice(), expected);
}

type LifecycleTrace = Rc<RefCell<Vec<(String, u64, Option<OrderStatus>, usize)>>>;

// Records each hook of one order lifecycle with the clock time, and with the entry order status
// and open position count that the hook reads from the cache
struct OrderLifecycleStrategy {
    core: StrategyCore,
    instrument_id: InstrumentId,
    entry_id: Cell<Option<ClientOrderId>>,
    trace: LifecycleTrace,
}

nautilus_strategy!(OrderLifecycleStrategy, {
    fn on_order_initialized(&mut self, _event: OrderInitialized) {
        self.record("on_order_initialized");
    }

    fn on_order_submitted(&mut self, _event: OrderSubmitted) {
        self.record("on_order_submitted");
    }

    fn on_order_accepted(&mut self, _event: OrderAccepted) {
        self.record("on_order_accepted");
    }

    fn on_order_filled(&mut self, event: &OrderFilled) {
        self.record("on_order_filled");
        self.publish_signal("lifecycle", "filled".to_owned(), event.ts_event);
        self.record("on_order_filled returned");
    }

    fn on_order_event(&mut self, event: OrderEventAny) {
        self.record(format!("on_order_event {:?}", event.event_type()));
    }

    fn on_position_opened(&mut self, _event: PositionOpened) {
        self.record("on_position_opened");
    }
});

impl OrderLifecycleStrategy {
    fn record(&self, hook: impl Into<String>) {
        let cache = self.cache_rc();
        let cache = cache.borrow();
        let status = self
            .entry_id
            .get()
            .and_then(|id| cache.order(&id).map(|order| order.status()));
        let open = cache.positions_open_count(None, Some(&self.instrument_id), None, None, None);
        let ts = self.clock().timestamp_ns().as_u64();
        self.trace
            .borrow_mut()
            .push((format!("strategy {}", hook.into()), ts, status, open));
    }
}

impl Debug for OrderLifecycleStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(OrderLifecycleStrategy)).finish()
    }
}

impl DataActor for OrderLifecycleStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        self.subscribe_signal("lifecycle", Some(100));
        self.clock()
            .set_time_alert_ns("alert", 1_000_000_000.into(), None, None)?;
        Ok(())
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        self.record(format!("on_quote {}", quote.bid_price));

        if self.entry_id.get().is_none() {
            let instrument_id = self.instrument_id;
            let order = self
                .order()
                .limit()
                .instrument_id(instrument_id)
                .order_side(OrderSide::Buy)
                .quantity(Quantity::from("1.000"))
                .price(quote.ask_price)
                .call();
            self.entry_id.set(Some(order.client_order_id()));
            self.submit_order(order, None, None, None)?;
            self.record("submit_order returned");
        }

        Ok(())
    }

    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
        self.record(format!("on_time_event {}", event.name));
        Ok(())
    }

    fn on_signal(&mut self, signal: &Signal) -> anyhow::Result<()> {
        self.record(format!("on_signal {}", signal.value));

        if signal.value == "filled" {
            self.publish_signal("lifecycle", "acknowledged".to_owned(), signal.ts_event);
            self.record("on_signal returned");
        }

        Ok(())
    }
}

// Receives each lifecycle signal after the strategy, which subscribes with a higher priority
#[derive(Debug)]
struct LifecycleObserver {
    core: DataActorCore,
    instrument_id: InstrumentId,
    trace: LifecycleTrace,
}

nautilus_actor!(LifecycleObserver);

impl DataActor for LifecycleObserver {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_signal("lifecycle", Some(10));
        Ok(())
    }

    fn on_signal(&mut self, signal: &Signal) -> anyhow::Result<()> {
        let open = self.cache_rc().borrow().positions_open_count(
            None,
            Some(&self.instrument_id),
            None,
            None,
            None,
        );
        let ts = self.clock().timestamp_ns().as_u64();
        self.trace.borrow_mut().push((
            format!("observer on_signal {}", signal.value),
            ts,
            None,
            open,
        ));
        Ok(())
    }
}

fn run_order_lifecycle(
    instrument: &InstrumentAny,
) -> Vec<(String, u64, Option<OrderStatus>, usize)> {
    let mut engine = create_engine();
    let instrument_id = instrument.id();
    engine.add_instrument(instrument).unwrap();
    let trace = LifecycleTrace::default();
    engine
        .add_actor(LifecycleObserver {
            core: DataActorCore::new(DataActorConfig::default()),
            instrument_id,
            trace: trace.clone(),
        })
        .unwrap();

    let config = StrategyConfig {
        strategy_id: Some(StrategyId::from("LIFECYCLE-001")),
        order_id_tag: Some("001".to_string()),
        ..Default::default()
    };

    engine
        .add_strategy(OrderLifecycleStrategy {
            core: StrategyCore::new(config),
            instrument_id,
            entry_id: Cell::new(None),
            trace: trace.clone(),
        })
        .unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.50", "1001.50", 2_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();
    engine.dispose();

    trace.take()
}

#[rstest]
fn test_order_lifecycle_hooks_follow_publication_order(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);

    let first = run_order_lifecycle(&instrument);
    let second = run_order_lifecycle(&instrument);

    let initialized = Some(OrderStatus::Initialized);
    let submitted = Some(OrderStatus::Submitted);
    let filled = Some(OrderStatus::Filled);
    let expected = [
        ("strategy on_quote 1000.00", 1_000_000_000, None, 0),
        (
            "strategy submit_order returned",
            1_000_000_000,
            initialized,
            0,
        ),
        (
            "strategy on_order_initialized",
            1_000_000_000,
            initialized,
            0,
        ),
        (
            "strategy on_order_event Initialized",
            1_000_000_000,
            initialized,
            0,
        ),
        ("strategy on_order_submitted", 1_000_000_000, submitted, 0),
        (
            "strategy on_order_event Submitted",
            1_000_000_000,
            submitted,
            0,
        ),
        ("strategy on_order_accepted", 1_000_000_000, filled, 1),
        ("strategy on_order_event Accepted", 1_000_000_000, filled, 1),
        ("strategy on_order_filled", 1_000_000_000, filled, 1),
        (
            "strategy on_order_filled returned",
            1_000_000_000,
            filled,
            1,
        ),
        ("strategy on_order_event Filled", 1_000_000_000, filled, 1),
        ("strategy on_position_opened", 1_000_000_000, filled, 1),
        ("strategy on_signal filled", 1_000_000_000, filled, 1),
        ("strategy on_signal returned", 1_000_000_000, filled, 1),
        ("observer on_signal filled", 1_000_000_000, None, 1),
        ("strategy on_signal acknowledged", 1_000_000_000, filled, 1),
        ("observer on_signal acknowledged", 1_000_000_000, None, 1),
        ("strategy on_time_event alert", 1_000_000_000, filled, 1),
        ("strategy on_quote 1000.50", 2_000_000_000, filled, 1),
    ]
    .map(|(hook, ts, status, open)| (hook.to_owned(), ts, status, open));
    assert_eq!(first, expected);
    assert_eq!(second, first);
}

#[rstest]
#[case::venue_update(true, false, 20, OrderStatus::Accepted)]
#[case::control(false, false, 10, OrderStatus::Accepted)]
#[case::pending_cancel(true, true, 20, OrderStatus::Canceled)]
fn test_stop_modify_rejection_reaches_strategy(
    #[case] add_entry: bool,
    #[case] cancel_on_update: bool,
    #[case] expected_quantity: u64,
    #[case] expected_status: OrderStatus,
) {
    let instrument = option_underlying_equity(Venue::from("SIM"));
    let instrument_id = instrument.id();

    let bar_type = BarType::new(
        instrument_id,
        BarSpecification::new(1, BarAggregation::Hour, PriceType::Last),
        AggregationSource::External,
    );
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(instrument_id.venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Cash)
                .book_type(BookType::L1_MBP)
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .starting_balances(vec![Money::from("100_000 USD")])
                .use_reduce_only(true)
                .latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
                    DurationNanos::from_secs(1),
                    DurationNanos::default(),
                    DurationNanos::default(),
                    DurationNanos::default(),
                )))
                .build()
                .unwrap(),
        )
        .unwrap();
    engine.add_instrument(&instrument).unwrap();
    let rejections = Rc::new(RefCell::new(Vec::new()));
    let stop_id = ClientOrderId::from("STOP-001");
    engine
        .add_strategy(StopModifyRejection {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("STOP-MODIFY-001")),
                order_id_tag: Some("001".to_string()),
                ..Default::default()
            }),
            bar_type,
            bar_count: 0,
            stop_id,
            add_entry,
            cancel_on_update,
            rejections: Rc::clone(&rejections),
        })
        .unwrap();

    let bars = (1..=8)
        .map(|i| {
            let ts = UnixNanos::new(i * 3_600_000_000_000);
            Data::Bar(Bar::new(
                bar_type,
                Price::from("103.00"),
                Price::from("104.00"),
                Price::from("102.00"),
                Price::from("103.00"),
                Quantity::from(1_000_000),
                ts,
                ts,
            ))
        })
        .collect();

    engine.add_data(bars, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let stop = cache.order(&stop_id).unwrap();
    let events = stop.events();

    let request_events: Vec<_> = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                OrderEventAny::PendingUpdate(_)
                    | OrderEventAny::Updated(_)
                    | OrderEventAny::PendingCancel(_)
                    | OrderEventAny::ModifyRejected(_)
                    | OrderEventAny::Canceled(_)
            )
        })
        .collect();

    let expected_kinds = match (add_entry, cancel_on_update) {
        (false, _) => vec![
            OrderEventType::PendingUpdate,
            OrderEventType::ModifyRejected,
        ],
        (true, false) => vec![
            OrderEventType::PendingUpdate,
            OrderEventType::Updated,
            OrderEventType::ModifyRejected,
        ],
        (true, true) => vec![
            OrderEventType::PendingUpdate,
            OrderEventType::Updated,
            OrderEventType::PendingCancel,
            OrderEventType::ModifyRejected,
            OrderEventType::Canceled,
        ],
    };

    let actual_kinds: Vec<_> = request_events
        .iter()
        .map(|event| event.event_type())
        .collect();
    assert_eq!(actual_kinds, expected_kinds);
    assert_eq!(stop.status(), expected_status);
    assert_eq!(stop.quantity(), Quantity::from(expected_quantity));
    assert_eq!(stop.trigger_price(), Some(Price::from("99.00")));
    let rejections = rejections.borrow();
    assert_eq!(rejections.len(), 1);
    assert_eq!(rejections[0].0.client_order_id, stop_id);
    assert_eq!(
        rejections[0].0.reason,
        Ustr::from(
            "STOP_MARKET SELL order new stop px of 110.00 was in the market: bid=103.00, ask=103.00"
        ),
    );
    // A queued rejection callback runs after the venue has applied the cancel
    assert_eq!(rejections[0].1, expected_status);
    assert_eq!(
        request_events.iter().find_map(|event| match event {
            OrderEventAny::ModifyRejected(rejection) => Some(rejection),
            _ => None,
        }),
        Some(&rejections[0].0),
    );
}

#[derive(Debug)]
struct StopModifyRejection {
    core: StrategyCore,
    bar_type: BarType,
    bar_count: usize,
    stop_id: ClientOrderId,
    add_entry: bool,
    cancel_on_update: bool,
    rejections: Rc<RefCell<Vec<(OrderModifyRejected, OrderStatus)>>>,
}

nautilus_strategy!(StopModifyRejection, {
    fn on_order_updated(&mut self, event: OrderUpdated) {
        if self.cancel_on_update && event.client_order_id == self.stop_id {
            self.cancel_order(self.stop_id, None, None).unwrap();
        }
    }

    fn on_order_modify_rejected(&mut self, event: OrderModifyRejected) {
        let status = self.cache().order(&self.stop_id).unwrap().status();
        self.rejections.borrow_mut().push((event, status));
    }
});

impl DataActor for StopModifyRejection {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_bars(self.bar_type, None, None);
        Ok(())
    }

    fn on_bar(&mut self, _bar: &Bar) -> anyhow::Result<()> {
        self.bar_count += 1;

        match self.bar_count {
            1 | 4 if self.bar_count == 1 || self.add_entry => {
                let order = self
                    .order()
                    .market()
                    .instrument_id(self.bar_type.instrument_id())
                    .order_side(OrderSide::Buy)
                    .quantity(Quantity::from(10))
                    .call();
                self.submit_order(order, None, None, None)?;
            }
            3 => {
                let order = self
                    .order()
                    .stop_market()
                    .instrument_id(self.bar_type.instrument_id())
                    .order_side(OrderSide::Sell)
                    .quantity(Quantity::from(10))
                    .trigger_price(Price::from("99.00"))
                    .reduce_only(true)
                    .client_order_id(self.stop_id)
                    .call();
                self.submit_order(order, None, None, None)?;
            }
            5 => {
                self.modify_order(
                    self.stop_id,
                    Some(Quantity::from(10)),
                    None,
                    Some(Price::from("110.00")),
                    None,
                    None,
                )?;
            }
            _ => {}
        }

        Ok(())
    }
}

struct EmulatedStopEntryOnQuote {
    core: StrategyCore,
    instrument_id: InstrumentId,
    trade_size: Quantity,
    trigger_price: Price,
    position_id: Option<PositionId>,
    submitted: Cell<bool>,
}

impl EmulatedStopEntryOnQuote {
    fn new(instrument_id: InstrumentId, trade_size: Quantity, trigger_price: Price) -> Self {
        Self::with_position(instrument_id, trade_size, trigger_price, None)
    }

    fn with_position(
        instrument_id: InstrumentId,
        trade_size: Quantity,
        trigger_price: Price,
        position_id: Option<PositionId>,
    ) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("EMULATED-STOP-ENTRY-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            trade_size,
            trigger_price,
            position_id,
            submitted: Cell::new(false),
        }
    }
}

nautilus_strategy!(EmulatedStopEntryOnQuote);

impl Debug for EmulatedStopEntryOnQuote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(EmulatedStopEntryOnQuote))
            .finish()
    }
}

impl DataActor for EmulatedStopEntryOnQuote {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_reset(&mut self) -> anyhow::Result<()> {
        self.submitted.set(false);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        if self.submitted.get() {
            return Ok(());
        }
        self.submitted.set(true);

        let instrument_id = self.instrument_id;
        let trade_size = self.trade_size;
        let trigger_price = self.trigger_price;
        let order = self
            .order()
            .stop_market()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(trade_size)
            .trigger_price(trigger_price)
            .trigger_type(TriggerType::BidAsk)
            .emulation_trigger(TriggerType::BidAsk)
            .call();
        self.submit_order(order, self.position_id, None, None)
    }
}

#[rstest]
fn test_emulated_stop_entry_releases_to_execution(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    engine
        .add_strategy(EmulatedStopEntryOnQuote::new(
            instrument_id,
            Quantity::from("1.000"),
            Price::from("1005.00"),
        ))
        .unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1005.00", "1006.00", 2_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();
    let orders = cache.orders(None, Some(&instrument_id), None, None, None);
    let [order] = orders.as_slice() else {
        panic!("expected one emulated stop entry order");
    };

    assert_eq!(order.status(), OrderStatus::Filled);
    assert!(
        order
            .events()
            .iter()
            .any(|event| matches!(event, OrderEventAny::Emulated(_)))
    );
    assert!(
        order
            .events()
            .iter()
            .any(|event| matches!(event, OrderEventAny::Released(_)))
    );
    assert!(
        order
            .events()
            .iter()
            .any(|event| matches!(event, OrderEventAny::Filled(_)))
    );
    assert_eq!(
        cache
            .positions_open(None, Some(&instrument_id), None, None, None)
            .len(),
        1,
    );
}

struct EmulatedTrailingStopOnQuote {
    core: StrategyCore,
    instrument_id: InstrumentId,
    trade_size: Quantity,
    trade_count: std::rc::Rc<Cell<u32>>,
    submitted: Cell<bool>,
}

impl EmulatedTrailingStopOnQuote {
    fn new(
        instrument_id: InstrumentId,
        trade_size: Quantity,
        trade_count: std::rc::Rc<Cell<u32>>,
    ) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("EMULATED-TRAILING-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            trade_size,
            trade_count,
            submitted: Cell::new(false),
        }
    }
}

nautilus_strategy!(EmulatedTrailingStopOnQuote);

impl Debug for EmulatedTrailingStopOnQuote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(EmulatedTrailingStopOnQuote))
            .finish()
    }
}

impl DataActor for EmulatedTrailingStopOnQuote {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        self.subscribe_trades(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        if self.submitted.get() {
            return Ok(());
        }
        self.submitted.set(true);

        let instrument_id = self.instrument_id;
        let trade_size = self.trade_size;
        let order = self
            .order()
            .trailing_stop_market()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(trade_size)
            .trailing_offset(Decimal::from(5))
            .trigger_price(Price::from("1010.00"))
            .trigger_type(TriggerType::BidAsk)
            .emulation_trigger(TriggerType::BidAsk)
            .call();
        self.submit_order(order, None, None, None)
    }

    fn on_trade(&mut self, _tick: &TradeTick) -> anyhow::Result<()> {
        self.trade_count.set(self.trade_count.get() + 1);
        Ok(())
    }
}

#[rstest]
fn test_emulated_trailing_stop_updates_trigger_and_releases(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let trade_count = std::rc::Rc::new(Cell::new(0));
    engine
        .add_strategy(EmulatedTrailingStopOnQuote::new(
            instrument_id,
            Quantity::from("1.000"),
            trade_count.clone(),
        ))
        .unwrap();

    let data = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        trade(instrument_id, "999.50", "1.000", 1_500_000_000),
        quote(instrument_id, "995.00", "996.00", 2_000_000_000),
        quote(instrument_id, "1001.00", "1001.50", 3_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();
    let orders = cache.orders(None, Some(&instrument_id), None, None, None);
    let [order] = orders.as_slice() else {
        panic!("expected one emulated trailing stop order");
    };

    assert_eq!(trade_count.get(), 1);
    assert_eq!(order.status(), OrderStatus::Filled);
    assert!(
        order
            .events()
            .iter()
            .any(|event| matches!(event, OrderEventAny::Updated(_)))
    );
    assert!(
        order
            .events()
            .iter()
            .any(|event| matches!(event, OrderEventAny::Released(_)))
    );
}

struct EmulatedBracketOnQuote {
    core: StrategyCore,
    instrument_id: InstrumentId,
    trade_size: Quantity,
    submitted: Cell<bool>,
}

impl EmulatedBracketOnQuote {
    fn new(instrument_id: InstrumentId, trade_size: Quantity) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("EMULATED-BRACKET-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            trade_size,
            submitted: Cell::new(false),
        }
    }
}

nautilus_strategy!(EmulatedBracketOnQuote);

impl Debug for EmulatedBracketOnQuote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(EmulatedBracketOnQuote)).finish()
    }
}

impl DataActor for EmulatedBracketOnQuote {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        if self.submitted.get() {
            return Ok(());
        }
        self.submitted.set(true);

        let instrument_id = self.instrument_id;
        let trade_size = self.trade_size;
        let orders = self
            .order()
            .bracket()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(trade_size)
            .emulation_trigger(TriggerType::BidAsk)
            .contingency_type(ContingencyType::Oco)
            .tp_price(Price::from("1010.00"))
            .tp_post_only(false)
            .sl_trigger_price(Price::from("990.00"))
            .call();
        self.submit_order_list(orders, None, None, None)
    }
}

#[rstest]
fn test_emulated_oco_cancels_sibling_without_reentrant_borrow(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    engine
        .add_strategy(EmulatedBracketOnQuote::new(
            instrument_id,
            Quantity::from("1.000"),
        ))
        .unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1010.00", "1011.00", 2_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();
    let orders = cache.orders(None, Some(&instrument_id), None, None, None);
    let stop_loss_tag = Ustr::from("STOP_LOSS");
    let take_profit_tag = Ustr::from("TAKE_PROFIT");
    let stop_loss = orders
        .iter()
        .find(|order| {
            order
                .tags()
                .is_some_and(|tags| tags.contains(&stop_loss_tag))
        })
        .expect("expected stop-loss child order");
    let take_profit = orders
        .iter()
        .find(|order| {
            order
                .tags()
                .is_some_and(|tags| tags.contains(&take_profit_tag))
        })
        .expect("expected take-profit child order");

    assert_eq!(orders.len(), 3);
    assert_eq!(take_profit.status(), OrderStatus::Filled);
    assert_eq!(stop_loss.status(), OrderStatus::Canceled);
    assert!(
        stop_loss
            .events()
            .iter()
            .any(|event| matches!(event, OrderEventAny::Canceled(_)))
    );
}

#[rstest]
fn test_reset_between_emulated_runs_clears_order_emulator_state(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    engine
        .add_strategy(EmulatedStopEntryOnQuote::with_position(
            instrument_id,
            Quantity::from("1.000"),
            Price::from("1010.00"),
            Some(PositionId::from("P-EMULATED-RESET-001")),
        ))
        .unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1002.00", "1003.00", 2_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();
    {
        let emulator = engine.kernel().order_emulator.get_emulator();
        assert!(emulator.get_matching_core(&instrument_id).is_some());
        assert_eq!(emulator.subscribed_quotes(), vec![instrument_id]);
        assert_eq!(emulator.subscribed_strategy_count(), 1);
        assert_eq!(emulator.monitored_position_count(), 1);
        assert_eq!(emulator.get_submit_order_commands().len(), 1);
    }

    engine.reset().unwrap();
    {
        let emulator = engine.kernel().order_emulator.get_emulator();
        assert!(emulator.get_matching_core(&instrument_id).is_none());
        assert!(emulator.subscribed_quotes().is_empty());
        assert!(emulator.subscribed_trades().is_empty());
        assert_eq!(emulator.subscribed_strategy_count(), 0);
        assert_eq!(emulator.monitored_position_count(), 0);
        assert!(emulator.get_submit_order_commands().is_empty());
    }

    engine.run(None, None, None, false).unwrap();
    let emulator = engine.kernel().order_emulator.get_emulator();
    assert!(emulator.get_matching_core(&instrument_id).is_some());
    assert_eq!(emulator.subscribed_quotes(), vec![instrument_id]);
    assert_eq!(emulator.subscribed_strategy_count(), 1);
    assert_eq!(emulator.monitored_position_count(), 1);
    assert_eq!(emulator.get_submit_order_commands().len(), 1);
}

#[rstest]
#[case::timer_only(&[], 1)]
#[case::replay_gap(&[1, 40], 1)]
#[case::tail_flush(&[1, 100], 1)]
#[case::overdue(&[40], 40)]
fn test_timer_cancellation_before_later_events(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] quote_times: &[u64],
    #[case] start_ns: u64,
    #[values(false, true)] cancel_all: bool,
) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let clock = Rc::clone(&engine.kernel().clock);
    let callback_clock = Rc::clone(&clock);
    let events = Rc::new(RefCell::new(Vec::new()));
    let observed = Rc::clone(&events);
    let timer_name = "self_cancel";

    let callback = TimeEventCallback::RustLocal(Rc::new(move |event: TimeEvent| {
        let ts_now = callback_clock.borrow().timestamp_ns();
        if cancel_all {
            callback_clock.borrow_mut().cancel_timers();
        } else {
            callback_clock.borrow_mut().cancel_timer(timer_name);
        }

        observed
            .borrow_mut()
            .push((event.ts_event, event.ts_init, ts_now));
    }));

    clock
        .borrow_mut()
        .set_timer_ns(
            timer_name,
            DurationNanos::new(10),
            Some(UnixNanos::from(1)),
            None,
            Some(callback),
            None,
            None,
        )
        .unwrap();

    if !quote_times.is_empty() {
        let data = quote_times
            .iter()
            .map(|&ts| quote(instrument_id, "1000.00", "1001.00", ts))
            .collect();
        engine.add_data(data, None, true, true).unwrap();
    }

    engine
        .run(
            Some(UnixNanos::from(start_ns)),
            Some(UnixNanos::from(40)),
            None,
            false,
        )
        .unwrap();
    engine.dispose();

    assert_eq!(
        *events.borrow(),
        vec![(
            UnixNanos::from(11),
            UnixNanos::from(11),
            UnixNanos::from(11)
        )],
    );
}

#[rstest]
fn test_timer_cancellation_across_component_clocks(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    engine.add_strategy(EmptyStrategy::new()).unwrap();

    let target_clock = engine.kernel().trader.borrow().get_component_clocks()[0].clone();
    let events = Rc::new(RefCell::new(Vec::new()));
    let target_events = Rc::clone(&events);
    let target = "target";
    target_clock
        .borrow_mut()
        .set_time_alert_ns(
            target,
            UnixNanos::from(31),
            Some(TimeEventCallback::RustLocal(Rc::new(move |event| {
                target_events.borrow_mut().push(event.ts_event);
            }))),
            None,
        )
        .unwrap();

    let observed = Rc::clone(&events);
    engine
        .kernel()
        .clock
        .borrow_mut()
        .set_time_alert_ns(
            "cancel_target",
            UnixNanos::from(11),
            Some(TimeEventCallback::RustLocal(Rc::new(move |event| {
                target_clock.borrow_mut().cancel_timer(target);
                observed.borrow_mut().push(event.ts_event);
            }))),
            None,
        )
        .unwrap();

    let data = [1, 40]
        .into_iter()
        .map(|ts| quote(instrument_id, "1000.00", "1001.00", ts))
        .collect();
    engine.add_data(data, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();
    engine.dispose();

    assert_eq!(*events.borrow(), vec![UnixNanos::from(11)]);
}

#[rstest]
#[case::replay_gap(40, true, 40)]
#[case::tail_flush(100, false, 11)]
fn test_timer_expired_deadline_preserves_event_order(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] last_quote: u64,
    #[case] later_alert: bool,
    #[case] expected_end: u64,
) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let events = Rc::new(RefCell::new(Vec::new()));
    let observed = Rc::clone(&events);
    let cache = Rc::clone(&engine.kernel().cache);
    let callback = TimeEventCallback::RustLocal(Rc::new(move |event| {
        let quote_ts = cache.borrow().quote(&instrument_id).unwrap().ts_init;
        observed.borrow_mut().push((event.ts_event, quote_ts));
    }));

    let clock = Rc::clone(&engine.kernel().clock);
    clock
        .borrow_mut()
        .set_timer_ns(
            "stopped",
            DurationNanos::new(10),
            Some(UnixNanos::from(1)),
            Some(UnixNanos::from(15)),
            Some(callback.clone()),
            None,
            None,
        )
        .unwrap();

    if later_alert {
        clock
            .borrow_mut()
            .set_time_alert_ns("later", UnixNanos::from(31), Some(callback), None)
            .unwrap();
    }

    let data = [1, last_quote]
        .into_iter()
        .map(|ts| quote(instrument_id, "1000.00", "1001.00", ts))
        .collect();
    engine.add_data(data, None, true, true).unwrap();

    engine
        .run(None, Some(UnixNanos::from(40)), None, false)
        .unwrap();
    let result = engine.get_result();
    engine.dispose();

    let mut expected = vec![(UnixNanos::from(11), UnixNanos::from(1))];
    if later_alert {
        expected.push((UnixNanos::from(31), UnixNanos::from(1)));
    }

    assert_eq!(*events.borrow(), expected);
    assert_eq!(result.backtest_end, Some(UnixNanos::from(expected_end)));
}

// Strategy that sets two timers at the same timestamp, each submitting
// a market order. Tests that all same-timestamp timer commands are settled.
struct DualTimerStrategy {
    core: StrategyCore,
    instrument_id: InstrumentId,
    trade_size: Quantity,
    timer_ts: u64,
    timer_count: AtomicU32,
}

impl DualTimerStrategy {
    fn new(instrument_id: InstrumentId, trade_size: Quantity, timer_ts: u64) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("DUAL-TIMER-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            trade_size,
            timer_ts,
            timer_count: AtomicU32::new(0),
        }
    }
}

nautilus_strategy!(DualTimerStrategy);

impl Debug for DualTimerStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(DualTimerStrategy)).finish()
    }
}

impl DataActor for DualTimerStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        let timer_ns = self.timer_ts.into();
        self.clock()
            .set_time_alert_ns("timer_a", timer_ns, None, None)?;
        self.clock()
            .set_time_alert_ns("timer_b", timer_ns, None, None)?;
        Ok(())
    }

    fn on_time_event(&mut self, _event: &TimeEvent) -> anyhow::Result<()> {
        let count = self.timer_count.fetch_add(1, Ordering::Relaxed);
        let side = if count == 0 {
            OrderSide::Buy
        } else {
            OrderSide::Sell
        };
        let instrument_id = self.instrument_id;
        let trade_size = self.trade_size;
        let order = self
            .order()
            .market()
            .instrument_id(instrument_id)
            .order_side(side)
            .quantity(trade_size)
            .call();
        self.submit_order(order, None, None, None)?;
        Ok(())
    }
}

#[rstest]
fn test_all_same_timestamp_timer_commands_settled(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    // Timer fires at 30s, between data points at 0s and 60s
    let timer_ts: u64 = 30_000_000_000;
    let strategy = DualTimerStrategy::new(instrument_id, Quantity::from("1.000"), timer_ts);
    engine.add_strategy(strategy).unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1001.00", 0),
        quote(instrument_id, "1000.50", "1001.50", 60_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let bt_result = engine.get_result();
    assert_eq!(
        bt_result.total_orders, 2,
        "Expected 2 orders from dual timer callbacks, was {}",
        bt_result.total_orders
    );
}

struct SameTimestampTimerObserver {
    core: StrategyCore,
    instrument_id: InstrumentId,
    timer_ts: u64,
    quote_count: std::rc::Rc<Cell<u32>>,
    quote_count_at_timer: std::rc::Rc<Cell<u32>>,
    timer_count: std::rc::Rc<Cell<u32>>,
}

impl SameTimestampTimerObserver {
    fn new(
        instrument_id: InstrumentId,
        timer_ts: u64,
        quote_count: std::rc::Rc<Cell<u32>>,
        quote_count_at_timer: std::rc::Rc<Cell<u32>>,
        timer_count: std::rc::Rc<Cell<u32>>,
    ) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("SAME-TS-TIMER-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            timer_ts,
            quote_count,
            quote_count_at_timer,
            timer_count,
        }
    }
}

nautilus_strategy!(SameTimestampTimerObserver);

impl Debug for SameTimestampTimerObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(SameTimestampTimerObserver))
            .finish()
    }
}

impl DataActor for SameTimestampTimerObserver {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        let timer_ts = self.timer_ts;
        self.clock()
            .set_time_alert_ns("same_ts_timer", timer_ts.into(), None, None)?;
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        self.quote_count.set(self.quote_count.get() + 1);
        Ok(())
    }

    fn on_time_event(&mut self, _event: &TimeEvent) -> anyhow::Result<()> {
        self.timer_count.set(self.timer_count.get() + 1);
        self.quote_count_at_timer.set(self.quote_count.get());
        Ok(())
    }
}

#[rstest]
fn test_same_timestamp_timer_fires_after_data_batch(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quote_count = std::rc::Rc::new(Cell::new(0));
    let quote_count_at_timer = std::rc::Rc::new(Cell::new(0));
    let timer_count = std::rc::Rc::new(Cell::new(0));
    let timer_ts = 1_000_000_000;
    engine
        .add_strategy(SameTimestampTimerObserver::new(
            instrument_id,
            timer_ts,
            quote_count,
            quote_count_at_timer.clone(),
            timer_count.clone(),
        ))
        .unwrap();

    let quotes = vec![
        quote(instrument_id, "1000.00", "1001.00", 0),
        quote(instrument_id, "1000.50", "1001.50", timer_ts),
        quote(instrument_id, "1001.00", "1002.00", timer_ts),
    ];
    engine.add_data(quotes, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    assert_eq!(
        timer_count.get(),
        1,
        "same-timestamp timer should fire once",
    );
    assert_eq!(
        quote_count_at_timer.get(),
        3,
        "timer should fire after all same-timestamp quote data is processed",
    );
}

#[derive(Debug, PartialEq, Eq)]
enum BarReplayEvent {
    ExchangeQuote(UnixNanos, Price),
    Quote(UnixNanos, Price),
    Bar(Box<Bar>, Option<UnixNanos>),
    Timer(UnixNanos),
}

struct ReplayQuoteRecorder(Rc<RefCell<Vec<BarReplayEvent>>>);

impl SimulationModule for ReplayQuoteRecorder {
    fn pre_process(&self, data: &Data) -> anyhow::Result<()> {
        if let Data::Quote(quote) = data {
            self.0.borrow_mut().push(BarReplayEvent::ExchangeQuote(
                quote.ts_init,
                quote.bid_price,
            ));
        }

        Ok(())
    }

    fn process(
        &self,
        _ts_now: UnixNanos,
        _ctx: &ExchangeContext,
    ) -> anyhow::Result<SimulationModuleResult> {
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

struct BarSubscriberStrategy {
    core: StrategyCore,
    instrument_id: InstrumentId,
    bar_type: BarType,
    boundary_alert: Option<UnixNanos>,
    startup_quantity: Option<Quantity>,
    received: Rc<RefCell<Vec<BarReplayEvent>>>,
}

impl BarSubscriberStrategy {
    fn new(instrument_id: InstrumentId, bar_type: BarType) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("BAR-SUB-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            bar_type,
            boundary_alert: None,
            startup_quantity: None,
            received: Rc::default(),
        }
    }
}

nautilus_strategy!(BarSubscriberStrategy);

impl Debug for BarSubscriberStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(BarSubscriberStrategy)).finish()
    }
}

impl DataActor for BarSubscriberStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        self.subscribe_bars(self.bar_type, None, None);

        if self.bar_type.is_composite() && self.bar_type.composite().is_internally_aggregated() {
            self.subscribe_bars(self.bar_type.composite(), None, None);
        }

        if let Some(boundary) = self.boundary_alert {
            let name = format!("TIME_BAR_{}", self.bar_type);
            self.clock()
                .set_time_alert_ns(&name, boundary, None, None)?;
        }

        if let Some(quantity) = self.startup_quantity {
            let instrument_id = self.instrument_id;
            let order = self
                .order()
                .market()
                .instrument_id(instrument_id)
                .order_side(OrderSide::Buy)
                .quantity(quantity)
                .call();
            self.submit_order(order, None, None, None)?;
        }

        Ok(())
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        self.received
            .borrow_mut()
            .push(BarReplayEvent::Quote(quote.ts_init, quote.bid_price));
        Ok(())
    }

    fn on_bar(&mut self, bar: &Bar) -> anyhow::Result<()> {
        let latest = self
            .cache()
            .quote(&self.instrument_id)
            .map(|quote| quote.ts_init);
        self.received
            .borrow_mut()
            .push(BarReplayEvent::Bar(Box::new(*bar), latest));
        Ok(())
    }

    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
        self.received
            .borrow_mut()
            .push(BarReplayEvent::Timer(event.ts_event));
        Ok(())
    }
}

#[rstest]
fn test_replay_time_bar_boundary(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[values(BarIntervalType::LeftOpen, BarIntervalType::RightOpen)] interval: BarIntervalType,
    #[values(false, true)] timestamp_on_close: bool,
) {
    let config = BacktestEngineConfig {
        data_engine: Some(DataEngineConfig {
            time_bars_interval_type: interval,
            time_bars_timestamp_on_close: timestamp_on_close,
            time_bars_build_with_no_updates: false,
            ..DataEngineConfig::default()
        }),
        ..BacktestEngineConfig::default()
    };

    let fee_model = FeeModelAny::MakerTaker(MakerTakerFeeModel::zero());
    let received = Rc::default();
    let recorder = ReplayQuoteRecorder(Rc::clone(&received));
    let modules = vec![SimulationModuleHandle::new(recorder)];
    let mut engine = create_engine_with_modules(config, fee_model.into(), modules);
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    let spec = BarSpecification::new(1, BarAggregation::Minute, PriceType::Bid);
    let bar_type = BarType::new(instrument_id, spec, AggregationSource::Internal);
    let second = 1_000_000_000;
    let open = 3_600 * second;
    let close = open + 60 * second;
    let next_close = close + 60 * second;
    let mut strategy = BarSubscriberStrategy::new(instrument_id, bar_type);
    strategy.boundary_alert = Some(close.into());
    strategy.received = Rc::clone(&received);
    engine.add_strategy(strategy).unwrap();

    let quotes = vec![
        quote(instrument_id, "1003.00", "1007.00", open + 30 * second),
        quote(instrument_id, "1001.00", "1007.00", open + 59 * second),
        quote(instrument_id, "1002.00", "1007.00", close),
        quote(instrument_id, "1004.00", "1007.00", close),
        quote(instrument_id, "1005.00", "1007.00", close + 1),
        quote(instrument_id, "1006.00", "1007.00", next_close + 1),
    ];

    let mut expected: Vec<_> = quotes
        .iter()
        .flat_map(|data| {
            let Data::Quote(quote) = data else {
                unreachable!()
            };

            [
                BarReplayEvent::ExchangeQuote(quote.ts_init, quote.bid_price),
                BarReplayEvent::Quote(quote.ts_init, quote.bid_price),
            ]
        })
        .collect();

    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let bar = |prices: [&str; 4], volume: &str, close_ns: u64, latest: u64| {
        let ts_event = if timestamp_on_close {
            close_ns
        } else {
            close_ns - 60 * second
        };

        let [open, high, low, last] = prices.map(Price::from);

        let bar = Bar::new(
            bar_type,
            open,
            high,
            low,
            last,
            Quantity::from(volume),
            ts_event.into(),
            close_ns.into(),
        );

        BarReplayEvent::Bar(Box::new(bar), Some(latest.into()))
    };

    let (first, next, bar_index) = match interval {
        BarIntervalType::LeftOpen => (
            bar(
                ["1003.00", "1004.00", "1001.00", "1004.00"],
                "4.000",
                close,
                close,
            ),
            bar(["1005.00"; 4], "1.000", next_close, close + 1),
            8,
        ),
        BarIntervalType::RightOpen => (
            bar(
                ["1003.00", "1003.00", "1001.00", "1001.00"],
                "2.000",
                close,
                open + 59 * second,
            ),
            bar(
                ["1002.00", "1005.00", "1002.00", "1005.00"],
                "3.000",
                next_close,
                close + 1,
            ),
            4,
        ),
    };

    expected.insert(10, next);
    expected.insert(8, BarReplayEvent::Timer(close.into()));
    expected.insert(bar_index, first);
    assert_eq!(*received.borrow(), expected);
}

#[rstest]
fn test_replay_first_boundary_preserves_startup_order(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();

    let config = BacktestEngineConfig {
        data_engine: Some(DataEngineConfig {
            time_bars_interval_type: BarIntervalType::RightOpen,
            ..DataEngineConfig::default()
        }),
        ..BacktestEngineConfig::default()
    };

    let mut engine = BacktestEngine::new(config).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(instrument_id.venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USDT")])
                .use_message_queue(false)
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    engine.add_instrument(&instrument).unwrap();

    let bar_type = BarType::new(
        instrument_id,
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Bid),
        AggregationSource::Internal,
    );

    let quantity = Quantity::from("1.000");
    let mut strategy = BarSubscriberStrategy::new(instrument_id, bar_type);
    strategy.startup_quantity = Some(quantity);
    engine.add_strategy(strategy).unwrap();
    engine
        .add_data(
            vec![quote(
                instrument_id,
                "1001.00",
                "1007.00",
                3_600_000_000_000,
            )],
            None,
            true,
            true,
        )
        .unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let orders = cache.orders(None, Some(&instrument_id), None, None, None);

    let [order] = orders.as_slice() else {
        panic!("expected one startup order, found {}", orders.len());
    };

    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), quantity);
    assert_eq!(order.avg_px(), Some(dec!(1007)));
}

#[rstest]
#[case::internal("INTERNAL", true, false)]
#[case::external("EXTERNAL", false, false)]
#[case::stored_internal("INTERNAL", false, true)]
fn test_replay_composite_time_bar_includes_boundary_source_bar(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] source: &str,
    #[case] before_data: bool,
    #[case] stored_only: bool,
) {
    let config = BacktestEngineConfig {
        data_engine: Some(DataEngineConfig {
            time_bars_interval_type: BarIntervalType::RightOpen,
            time_bars_build_with_no_updates: false,
            ..DataEngineConfig::default()
        }),
        ..BacktestEngineConfig::default()
    };

    let fee_model = FeeModelAny::MakerTaker(MakerTakerFeeModel::zero());
    let mut engine = create_engine_with_config(config, fee_model.into());
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    let bar_type =
        BarType::from(format!("{instrument_id}-10-SECOND-BID-INTERNAL@5-SECOND-{source}").as_str());
    let strategy = BarSubscriberStrategy::new(instrument_id, bar_type);
    let received = Rc::clone(&strategy.received);
    engine.add_strategy(strategy).unwrap();

    let second = 1_000_000_000;
    let open = 3_600 * second;
    let first_quote_ns = open + second;
    let last_quote_ns = open + 6 * second;
    let close = open + 10 * second;

    let mut data = if stored_only {
        Vec::new()
    } else {
        vec![
            quote(instrument_id, "1003.00", "1007.00", first_quote_ns),
            quote(instrument_id, "1001.00", "1007.00", last_quote_ns),
            quote(instrument_id, "1004.00", "1007.00", close),
        ]
    };

    let first_px = Price::from("1003.00");
    let last_px = Price::from("1001.00");
    let source = bar_type.composite();

    let source_bar = |price, ts: u64| {
        Bar::new(
            source,
            price,
            price,
            price,
            price,
            Quantity::from("1.000"),
            ts.into(),
            ts.into(),
        )
    };

    let first_source = source_bar(first_px, open + 5 * second);
    let last_source = source_bar(last_px, close);
    if !before_data {
        data.extend([Data::Bar(first_source), Data::Bar(last_source)]);
    }

    if stored_only {
        engine
            .add_data(
                vec![quote(instrument_id, "1004.00", "1007.00", close)],
                None,
                true,
                true,
            )
            .unwrap();
    }

    engine.add_data(data, None, !stored_only, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let bar = Bar::new(
        bar_type.standard(),
        first_px,
        first_px,
        last_px,
        last_px,
        Quantity::from("2.000"),
        close.into(),
        close.into(),
    );

    let boundary_quote = BarReplayEvent::Quote(close.into(), Price::from("1004.00"));
    let mut expected = vec![
        BarReplayEvent::Quote(first_quote_ns.into(), first_px),
        BarReplayEvent::Quote(last_quote_ns.into(), last_px),
    ];

    if before_data {
        expected.insert(
            1,
            BarReplayEvent::Bar(Box::new(first_source), Some(first_quote_ns.into())),
        );
        expected.extend([
            BarReplayEvent::Bar(Box::new(last_source), Some(last_quote_ns.into())),
            BarReplayEvent::Bar(Box::new(bar), Some(last_quote_ns.into())),
            boundary_quote,
        ]);
    } else if stored_only {
        expected = vec![
            BarReplayEvent::Bar(Box::new(first_source), None),
            boundary_quote,
            BarReplayEvent::Bar(Box::new(last_source), Some(close.into())),
            BarReplayEvent::Bar(Box::new(bar), Some(close.into())),
        ];
    } else {
        expected.extend([
            boundary_quote,
            BarReplayEvent::Bar(Box::new(bar), Some(close.into())),
        ]);
    }

    assert_eq!(*received.borrow(), expected);
}

#[rstest]
fn test_replay_stored_bar_does_not_delay_later_tick_bar(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[values(false, true)] streaming: bool,
) {
    let config = BacktestEngineConfig {
        data_engine: Some(DataEngineConfig {
            time_bars_interval_type: BarIntervalType::RightOpen,
            time_bars_build_with_no_updates: false,
            ..DataEngineConfig::default()
        }),
        ..BacktestEngineConfig::default()
    };

    let mut engine = create_engine_with_config(
        config,
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
    );
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let bar_type = BarType::new(
        instrument_id,
        BarSpecification::new(1, BarAggregation::Second, PriceType::Bid),
        AggregationSource::Internal,
    );

    let strategy = BarSubscriberStrategy::new(instrument_id, bar_type);
    let received = Rc::clone(&strategy.received);
    engine.add_strategy(strategy).unwrap();

    let stored_time = UnixNanos::from(2_500_000_000);
    let first_tick = UnixNanos::from(3_500_000_000);
    let close = UnixNanos::from(4_000_000_000);
    let stored_price = Price::from("1000.00");
    let first_price = Price::from("1001.00");
    let boundary_price = Price::from("1002.00");
    let size = Quantity::from("1.000");

    let stored = Bar::new(
        bar_type,
        stored_price,
        stored_price,
        stored_price,
        stored_price,
        size,
        stored_time,
        stored_time,
    );

    engine
        .add_data(vec![Data::Bar(stored)], None, false, true)
        .unwrap();

    if streaming {
        engine.run(None, None, None, true).unwrap();
        engine.clear_data();
    }

    engine
        .add_data(
            vec![
                quote(instrument_id, "1001.00", "1007.00", first_tick.as_u64()),
                quote(instrument_id, "1002.00", "1007.00", close.as_u64()),
            ],
            None,
            true,
            true,
        )
        .unwrap();
    engine.run(None, None, None, false).unwrap();

    let tick_bar = Bar::new(
        bar_type,
        first_price,
        first_price,
        first_price,
        first_price,
        size,
        close,
        close,
    );

    assert_eq!(
        *received.borrow(),
        [
            BarReplayEvent::Bar(Box::new(stored), None),
            BarReplayEvent::Quote(first_tick, first_price),
            BarReplayEvent::Bar(Box::new(tick_bar), Some(first_tick)),
            BarReplayEvent::Quote(close, boundary_price),
        ],
    );
}

#[rstest]
fn test_streaming_no_dummy_bars_past_batch_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let bar_type = BarType::new(
        instrument_id,
        BarSpecification::new(5, BarAggregation::Second, PriceType::Mid),
        AggregationSource::Internal,
    );
    engine
        .add_strategy(BarSubscriberStrategy::new(instrument_id, bar_type))
        .unwrap();

    let batch1: Vec<Data> = (1..=10_u64)
        .map(|i| quote(instrument_id, "1000.00", "1000.10", i * 1_000_000_000))
        .collect();
    engine.add_data(batch1, None, true, true).unwrap();

    // Run with end far past data (100s), streaming=true.
    // Without the fix, timers fire from 10s to 100s producing ~18 dummy bars.
    // With the fix, only bars from the actual data period are built.
    let end = Some(UnixNanos::from(100_000_000_000_u64));
    engine.run(None, end, None, true).unwrap();

    let cache = engine.kernel().cache.borrow();
    let bars = cache.bars(&bar_type).unwrap_or_default();
    assert!(
        bars.len() <= 2,
        "Expected at most 2 bars from 10s of data with 5s bars, found {}",
        bars.len(),
    );
    drop(cache);

    // Batch 2: continues from where batch 1 left off (20s to 30s).
    // Gap bars (10-20s) fire naturally when time advances to batch 2 data.
    engine.clear_data();
    let batch2: Vec<Data> = (20..=30_u64)
        .map(|i| quote(instrument_id, "1001.00", "1001.10", i * 1_000_000_000))
        .collect();
    engine.add_data(batch2, None, true, true).unwrap();
    engine
        .run(None, Some(UnixNanos::from(30_000_000_000_u64)), None, false)
        .unwrap();

    // Batch 1 produced ~1 bar, batch 2 adds gap bars (10-20s) + data bars (20-30s)
    let cache = engine.kernel().cache.borrow();
    let bars = cache.bars(&bar_type).unwrap_or_default();
    assert!(
        bars.len() <= 6,
        "Expected at most 6 bars across both batches, found {}",
        bars.len(),
    );
}

#[rstest]
fn test_streaming_end_flushes_tail_timers(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let bar_type = BarType::new(
        instrument_id,
        BarSpecification::new(5, BarAggregation::Second, PriceType::Mid),
        AggregationSource::Internal,
    );
    engine
        .add_strategy(BarSubscriberStrategy::new(instrument_id, bar_type))
        .unwrap();

    let batch: Vec<Data> = (1..=10_u64)
        .map(|i| quote(instrument_id, "1000.00", "1000.10", i * 1_000_000_000))
        .collect();
    engine.add_data(batch, None, true, true).unwrap();

    // Node-style workflow: all batches use streaming=true, finalize with end()
    let end = Some(UnixNanos::from(20_000_000_000_u64));
    engine.run(None, end, None, true).unwrap();

    let cache = engine.kernel().cache.borrow();
    let bars_before_end = cache.bars(&bar_type).unwrap_or_default().len();
    assert!(
        bars_before_end <= 2,
        "Expected at most 2 bars before end(), found {bars_before_end}",
    );
    drop(cache);

    // end() should flush tail timers up to end_ns (20s),
    // producing gap bars between 10s and 20s
    engine.end().unwrap();

    let cache = engine.kernel().cache.borrow();
    let bars_after_end = cache.bars(&bar_type).unwrap_or_default().len();
    assert!(
        bars_after_end > bars_before_end,
        "end() should have flushed tail timers, but bar count unchanged: {bars_after_end}",
    );
    assert!(
        bars_after_end <= 4,
        "Expected at most 4 bars after end() flush to 20s, found {bars_after_end}",
    );
}

#[rstest]
fn test_engine_properties() {
    let config = BacktestEngineConfig::default();
    let engine = BacktestEngine::new(config).unwrap();

    assert_eq!(engine.trader_id().to_string(), "TRADER-001");
    assert!(!engine.instance_id().to_string().is_empty());
    assert_eq!(engine.iteration(), 0);
}

#[rstest]
fn test_list_venues_empty() {
    let engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    assert!(engine.list_venues().is_empty());
}

#[rstest]
fn test_list_venues_single() {
    let engine = create_engine();
    let venues = engine.list_venues();

    assert_eq!(venues.len(), 1);
    assert_eq!(venues[0], Venue::from("BINANCE"));
}

#[rstest]
fn test_list_venues_multiple() {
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
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(Venue::from("BYBIT"))
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let venues = engine.list_venues();
    assert_eq!(venues.len(), 2);
    assert_eq!(venues[0], Venue::from("BINANCE"));
    assert_eq!(venues[1], Venue::from("BYBIT"));
}

#[rstest]
fn test_iteration_advances_with_data(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    assert_eq!(engine.iteration(), 0);

    let quotes = vec![
        quote(instrument_id, "1000.00", "1000.10", 1_000_000_000),
        quote(instrument_id, "1000.50", "1000.60", 2_000_000_000),
        quote(instrument_id, "1001.00", "1001.10", 3_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    assert_eq!(engine.iteration(), 3);
}

#[rstest]
fn test_option_expiry_timer_closes_position_without_data_at_expiration() {
    let venue = Venue::from("OPRA");
    let expiration_ns = UnixNanos::from(2_000_000_000_u64);
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let underlying = option_underlying_equity(venue);
    let option = option_contract(venue, expiration_ns);
    let underlying_id = underlying.id();
    let option_id = option.id();
    engine.add_instrument(&underlying).unwrap();
    engine.add_instrument(&option).unwrap();
    engine
        .add_strategy(OpenOptionOnQuote::new(option_id, Quantity::from(1)))
        .unwrap();

    let data = vec![
        quote_with_size(
            option_id,
            "5.00",
            "5.10",
            "1",
            expiration_ns.as_u64() - 2_000,
        ),
        trade(
            underlying_id,
            "140.00",
            "100",
            expiration_ns.as_u64() - 1_000,
        ),
    ];
    engine.add_data(data, None, true, true).unwrap();

    engine
        .run(
            Some(UnixNanos::from(expiration_ns.as_u64() - 3_000)),
            Some(UnixNanos::from(expiration_ns.as_u64() + 1_000)),
            None,
            false,
        )
        .unwrap();

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();
    let open = cache.positions_open(None, Some(&option_id), None, None, None);
    assert!(
        open.is_empty(),
        "expected option expiration timer to close the position, found {}",
        open.len(),
    );

    let closed = cache.positions_closed(None, Some(&option_id), None, None, None);
    assert_eq!(closed.len(), 1);
}

#[rstest]
#[case::dated(5_000_000_000, "1", "100", "5.10", "6.00", dec!(10086))]
#[case::fractional(5_000_000_000, "0.1", "1", "1.00", "1.04", dec!(9996.004))]
fn test_flat_futures_style_option_clears_pending_equity(
    #[case] expiry: u64,
    #[case] qty: &str,
    #[case] multiplier: &str,
    #[case] entry: &str,
    #[case] exit: &str,
    #[case] equity: Decimal,
) {
    let venue = Venue::from("SIM");
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let fee = FixedFeeModel::new(Money::from("2 USD"), Some(false)).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("10000 USD")])
                .fee_model(FeeModelAny::Fixed(fee).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let qty = Quantity::from(qty);
    let multiplier = Quantity::from(multiplier);

    let instrument = if qty.precision == 0 {
        let InstrumentAny::OptionContract(mut option) = option_contract(venue, expiry.into())
        else {
            unreachable!();
        };

        option.premium_style = Some(OptionPremiumStyle::FuturesStyle);
        option.multiplier = multiplier;
        option.into_any()
    } else {
        let mut option = crypto_option_btc_deribit(2, 1, Price::from("0.01"), qty);
        option.id = InstrumentId::from("CRYPTO-OPTION.SIM");
        option.quote_currency = Currency::USD();
        option.settlement_currency = Currency::USD();
        option.activation_ns = UnixNanos::default();
        option.expiration_ns = expiry.into();
        option.multiplier = multiplier;
        option.lot_size = qty;
        option.min_notional = None;
        option.premium_style = Some(OptionPremiumStyle::FuturesStyle);
        option.into_any()
    };

    let id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    let mut strategy = OpenOptionOnQuote::new(id, qty);
    strategy.exit_at = Some(2_000_000_000.into());
    engine.add_strategy(strategy).unwrap();

    let quotes = vec![
        quote_with_size(id, entry, entry, &qty.to_string(), 1_000_000_000),
        quote_with_size(id, exit, exit, &qty.to_string(), 2_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, true).unwrap();
    let cache = engine.kernel().cache.borrow();
    let closed = cache.positions_closed(None, Some(&id), None, None, None);
    assert_eq!(closed.len(), 1);
    assert!(
        cache
            .positions_open(None, Some(&id), None, None, None)
            .is_empty()
    );
    drop(closed);
    drop(cache);
    let currency = Currency::USD();
    let total_equity = Money::from_decimal_exact(equity, currency).unwrap();
    assert_eq!(
        account_total(&engine, "SIM", currency),
        Some(Money::from("9996 USD"))
    );
    let mut portfolio = engine.kernel().portfolio.borrow_mut();
    assert_eq!(portfolio.equity(&venue, None)[&currency], total_equity);
    let snapshot = portfolio
        .build_snapshot(&AccountId::from("SIM-001"))
        .unwrap();
    assert_eq!(snapshot.total_equity, vec![total_equity]);
    drop(portfolio);

    engine.clear_data();
    let price = Price::from("7.00");

    let mark = InstrumentClose::new(
        id,
        price,
        InstrumentCloseType::Settlement,
        3_000_000_000.into(),
        3_000_000_000.into(),
    );

    let duplicate = InstrumentClose {
        ts_init: 3_000_000_001.into(),
        ..mark
    };

    engine
        .add_data(
            vec![
                Data::InstrumentClose(mark),
                Data::InstrumentClose(duplicate),
            ],
            None,
            true,
            true,
        )
        .unwrap();
    engine
        .run(Some(2_000_000_000.into()), None, None, true)
        .unwrap();
    assert_eq!(account_total(&engine, "SIM", currency), Some(total_equity));
    let equity = engine.kernel().portfolio.borrow_mut().equity(&venue, None);
    assert_eq!(equity[&currency], total_equity);
}

#[rstest]
fn test_futures_style_option_expires_during_shutdown_latency() {
    let venue = Venue::from("SIM");
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();

    let latency = StaticLatencyModel::new(
        DurationNanos::from_secs(1),
        DurationNanos::default(),
        DurationNanos::default(),
        DurationNanos::default(),
    );

    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("10000 USD")])
                .latency_model(LatencyModelHandle::new(latency))
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let InstrumentAny::OptionContract(mut option) =
        option_contract(venue, 3_500_000_000_u64.into())
    else {
        unreachable!();
    };

    option.premium_style = Some(OptionPremiumStyle::FuturesStyle);
    option.settlement_type = Some(SettlementType::Cash);
    let id = option.id;
    let underlying = option_underlying_equity(venue);
    let underlying_id = underlying.id();
    engine.add_instrument(&underlying).unwrap();
    engine.add_instrument(&option.into()).unwrap();
    engine
        .add_strategy(CloseOnStop::new(id, Quantity::from(1)))
        .unwrap();
    let data = vec![
        trade(underlying_id, "160.00", "1", 1_000_000_000),
        quote_with_size(id, "5.00", "5.10", "1", 1_000_000_001),
        quote_with_size(id, "5.00", "5.10", "1", 2_000_000_001),
        quote_with_size(id, "5.00", "5.10", "1", 3_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine
        .run(None, Some(3_000_000_000.into()), None, false)
        .unwrap();
    let cache = engine.kernel().cache.borrow();
    let closed = cache.positions_closed(None, Some(&id), None, None, None);
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].avg_px_close, Some(dec!(10)));
    assert_eq!(closed[0].realized_pnl, Some(Money::from("490 USD")));
    assert_eq!(
        account_total(&engine, "SIM", Currency::USD()),
        Some(Money::from("10490 USD"))
    );
}

#[rstest]
#[case::upfront(
    Some(OptionPremiumStyle::Upfront), OrderSide::Buy, Currency::USD(), SettlementType::Cash, false,
    ["999488 USD", "999488 USD", "999488 USD", "1000488 USD"]
)]
#[case::legacy(
    None, OrderSide::Buy, Currency::USD(), SettlementType::Cash, false,
    ["999488 USD", "999488 USD", "999488 USD", "1000488 USD"]
)]
#[case::futures_long(
    Some(OptionPremiumStyle::FuturesStyle), OrderSide::Buy, Currency::USD(), SettlementType::Cash, false,
    ["999998 USD", "1000213 USD", "1000138 USD", "1000488 USD"]
)]
#[case::futures_short(
    Some(OptionPremiumStyle::FuturesStyle), OrderSide::Sell, Currency::USD(), SettlementType::Cash, true,
    ["999998 USD", "999773 USD", "999848 USD", "999498 USD"]
)]
#[case::futures_delivery(
    Some(OptionPremiumStyle::FuturesStyle), OrderSide::Buy, Currency::USD(), SettlementType::Physical, false,
    ["999998 USD", "1000213 USD", "1000138 USD", "999488 USD"]
)]
#[case::missing_payout_fixing(
    Some(OptionPremiumStyle::Upfront), OrderSide::Buy, Currency::EUR(), SettlementType::Cash, true,
    ["999488 USD", "999488 USD", "999488 USD", "999488 USD"]
)]
fn test_option_premium_cash_flows(
    #[case] premium_style: Option<OptionPremiumStyle>,
    #[case] side: OrderSide,
    #[case] payout_currency: Currency,
    #[case] settlement_type: SettlementType,
    #[case] early_expiry: bool,
    #[case] expected: [&str; 4],
    #[values(false, true)] use_settlement: bool,
) {
    let venue = Venue::from("SIM");
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let fee = FixedFeeModel::new(Money::from("2 USD"), Some(false)).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .use_futures_settlement_for_exercise(use_settlement)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1000000 USD"), Money::from("321 EUR")])
                .fee_model(FeeModelAny::Fixed(fee).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let expiration = 4_000_000_000;

    let InstrumentAny::OptionContract(mut option) = option_contract(venue, expiration.into())
    else {
        unreachable!();
    };

    option.exercise_style = Some(ExerciseStyle::European);
    option.settlement_type = Some(settlement_type);
    option.settlement_currency = payout_currency;
    option.premium_style = premium_style;

    let id = option.id;

    let underlying = if settlement_type == SettlementType::Physical {
        let mut future =
            futures_contract_es(Some(0.into()), Some((expiration + 1_000_000_000).into()));
        future.id = InstrumentId::from("FUTURE.SIM");
        future.multiplier = Quantity::from(100);
        option.asset_class = future.asset_class;
        option.underlying = future.underlying;
        future.into_any()
    } else {
        option_underlying_equity(venue)
    };

    let underlying_id = underlying.id();
    option.underlying_instrument_id = Some(underlying_id);
    engine.add_instrument(&underlying).unwrap();
    engine.add_instrument(&option.into()).unwrap();

    let mut strategy = OpenOptionOnQuote::new(id, Quantity::from(1));
    strategy.order_side = side;
    engine.add_strategy(strategy).unwrap();

    let first_mark = InstrumentClose::new(
        id,
        Price::from("7.25"),
        InstrumentCloseType::Settlement,
        2_000_000_000.into(),
        2_000_000_000.into(),
    );

    let duplicate = InstrumentClose {
        ts_init: 2_000_000_001.into(),
        ..first_mark
    };

    let later_mark = InstrumentClose::new(
        id,
        Price::from("6.50"),
        InstrumentCloseType::Settlement,
        3_000_000_000.into(),
        3_000_000_000.into(),
    );

    let mut marks = vec![
        Data::InstrumentClose(first_mark),
        Data::InstrumentClose(duplicate),
    ];
    let mut expiry_data = Vec::new();

    if use_settlement && settlement_type == SettlementType::Physical {
        // A premature expiry notice must not suppress the option's own variation settlement
        marks.push(Data::InstrumentClose(InstrumentClose::new(
            id,
            Price::from("0.00"),
            InstrumentCloseType::ContractExpired,
            expiration.into(),
            2_500_000_000.into(),
        )));
        expiry_data.push(Data::InstrumentClose(InstrumentClose::new(
            underlying_id,
            Price::from("160.00"),
            InstrumentCloseType::Settlement,
            expiration.into(),
            expiration.into(),
        )));
    }

    if early_expiry {
        let ts = 3_500_000_000_u64.into();

        let close = InstrumentClose::new(
            id,
            Price::from("10.00"),
            InstrumentCloseType::ContractExpired,
            ts,
            ts,
        );

        expiry_data.push(Data::InstrumentClose(close));
    } else {
        expiry_data.push(trade(underlying_id, "160.00", "1", expiration + 1));
    }

    let mut start = None;

    for (stage, (data, balance)) in [
        (
            vec![
                trade(underlying_id, "160.00", "1", 1_000_000_000),
                quote_with_size(id, "5.00", "5.10", "1", 1_000_000_001),
            ],
            expected[0],
        ),
        (marks, expected[1]),
        (vec![Data::InstrumentClose(later_mark)], expected[2]),
        (expiry_data, expected[3]),
    ]
    .into_iter()
    .enumerate()
    {
        let end = data.last().map(HasTsInit::ts_init);
        engine.add_data(data, None, true, true).unwrap();
        engine.run(start, end, None, true).unwrap();
        start = end;
        assert_eq!(
            account_total(&engine, "SIM", Currency::USD()),
            Some(Money::from(balance))
        );
        assert_eq!(
            account_total(&engine, "SIM", Currency::EUR()),
            Some(Money::from("321 EUR"))
        );

        if stage < 3 {
            let equity = engine.kernel().portfolio.borrow_mut().equity(&venue, None);
            assert_eq!(equity[&Currency::USD()], Money::from("999988 USD"));
            assert_eq!(equity[&Currency::EUR()], Money::from("321 EUR"));
        }

        engine.clear_data();
    }

    let cache = engine.kernel().cache.borrow();
    let account = cache.account_for_venue(&venue).unwrap();

    let AccountAny::Margin(account) = &*account else {
        unreachable!();
    };

    assert_eq!(
        account.commission(&Currency::USD()),
        Some(Money::from("2 USD"))
    );
    let open = cache.positions_open(None, Some(&id), None, None, None);
    let closed = cache.positions_closed(None, Some(&id), None, None, None);

    if payout_currency != Currency::USD() {
        assert!(closed.is_empty());
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].quantity, Quantity::from(1));
        return;
    }

    assert!(open.is_empty());
    assert_eq!(closed.len(), 1);

    let close_price = match settlement_type {
        SettlementType::Cash => dec!(10),
        SettlementType::Physical => dec!(0),
    };

    assert_eq!(closed[0].avg_px_close, Some(close_price));
    assert_eq!(closed[0].settlement_currency, Currency::USD());
    assert_eq!(
        closed[0].realized_pnl,
        Some(Money::from(match (settlement_type, side) {
            (SettlementType::Physical, _) => "-512 USD",
            (SettlementType::Cash, OrderSide::Buy) => "488 USD",
            (SettlementType::Cash, OrderSide::Sell) => "-502 USD",
        }))
    );
    let delivered = cache.positions_open(None, Some(&underlying_id), None, None, None);

    if settlement_type == SettlementType::Physical {
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].quantity, Quantity::from(1));
        assert_eq!(delivered[0].entry, OrderSide::Buy);
        assert_eq!(delivered[0].avg_px_open, dec!(150));
        assert_eq!(delivered[0].settlement_currency, Currency::USD());
    } else {
        assert!(delivered.is_empty());
    }
}

#[rstest]
#[case::margin(AccountType::Margin, true, ["999490 USD", "1001490 USD", "986490 USD"])]
#[case::cash(AccountType::Cash, true, ["999490 USD", "999490 USD", "999490 USD"])]
#[case::no_scheduled_expiry(AccountType::Margin, false, ["999490 USD", "1001490 USD", "986490 USD"])]
fn test_cross_venue_futures_style_option_clears_for_delivery_account(
    #[case] account_type: AccountType,
    #[case] scheduled_expiry: bool,
    #[case] owner_balances: [&str; 3],
) {
    let venue = Venue::from("IB");
    let expiry = CALL_OPTION_EXPIRATION + 1_000_000_000;
    let equity = option_underlying_equity(venue);

    let InstrumentAny::OptionContract(mut delivered) = option_contract(venue, expiry.into()) else {
        unreachable!();
    };

    if !scheduled_expiry {
        delivered.expiration_ns = UnixNanos::default();
    }

    delivered.premium_style = Some(OptionPremiumStyle::FuturesStyle);
    delivered.settlement_type = Some(SettlementType::Cash);
    delivered.underlying_instrument_id = Some(equity.id());
    let (mut engine, parent, id) = prepare_call_option_expiry_timer(
        "160.00",
        account_type,
        OmsType::Netting,
        &delivered.into_any(),
        false,
    );
    engine.add_instrument(&equity).unwrap();

    if scheduled_expiry {
        let mut listed = OpenOptionOnQuote::new(id, Quantity::from(1));

        listed.core = StrategyCore::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("LISTED-OPTION-002")),
            order_id_tag: Some("002".to_string()),
            ..Default::default()
        });

        engine.add_strategy(listed).unwrap();
    }

    let prior = InstrumentClose::new(
        id,
        Price::from("160.00"),
        InstrumentCloseType::Settlement,
        (CALL_OPTION_EXPIRATION - 2_500).into(),
        (CALL_OPTION_EXPIRATION - 2_500).into(),
    );

    let duplicate = InstrumentClose {
        ts_init: (CALL_OPTION_EXPIRATION + 2).into(),
        ..prior
    };

    let clear = InstrumentClose {
        close_price: Price::from("170.00"),
        ts_event: (CALL_OPTION_EXPIRATION + 3).into(),
        ts_init: (CALL_OPTION_EXPIRATION + 3).into(),
        ..prior
    };

    let expiry_data = if scheduled_expiry {
        trade(equity.id(), "170.00", "1", expiry + 1)
    } else {
        let close = InstrumentClose::new(
            id,
            Price::from("20.00"),
            InstrumentCloseType::ContractExpired,
            expiry.into(),
            expiry.into(),
        );

        Data::InstrumentClose(close)
    };

    let owner = AccountId::from("OPRA-001");
    let usd = Currency::USD();
    let mut start = None;

    let listing_balances = if scheduled_expiry {
        ["1000000 USD", "1001000 USD", "986000 USD"]
    } else {
        ["1000000 USD"; 3]
    };

    for ((data, owner_balance), listing_balance) in [
        vec![
            Data::InstrumentClose(prior),
            quote_with_size(id, "159.00", "160.00", "1", CALL_OPTION_EXPIRATION - 2_250),
            Data::InstrumentClose(duplicate),
        ],
        vec![Data::InstrumentClose(clear)],
        vec![trade(equity.id(), "170.00", "1", expiry - 1), expiry_data],
    ]
    .into_iter()
    .zip(owner_balances)
    .zip(listing_balances)
    {
        let end = data.last().map(HasTsInit::ts_init);
        engine.add_data(data, None, true, true).unwrap();
        engine.run(start, end, None, true).unwrap();
        start = end;
        assert_eq!(
            account_total(&engine, "OPRA", usd),
            Some(Money::from(owner_balance))
        );
        assert_eq!(
            account_total(&engine, "IB", usd),
            Some(Money::from(listing_balance))
        );
        engine.clear_data();
    }

    let cache = engine.kernel().cache.borrow();
    let closed = cache.positions_closed(None, Some(&id), None, Some(&owner), None);

    let mut accepted_owners: Vec<_> = cache
        .orders(None, Some(&id), None, None, None)
        .into_iter()
        .filter(|order| {
            order
                .client_order_id()
                .as_str()
                .starts_with("EXPIRATION-IB-")
        })
        .flat_map(|order| {
            order
                .events()
                .into_iter()
                .filter_map(|event| match event {
                    OrderEventAny::Accepted(accepted) => Some(accepted.account_id),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .collect();

    accepted_owners.sort_unstable();
    let listing = AccountId::from("IB-001");

    if account_type == AccountType::Cash {
        assert_eq!(accepted_owners, vec![listing]);
        assert!(closed.is_empty());
        let parent = cache.positions_open(None, Some(&parent), None, Some(&owner), None);
        assert_eq!(parent.len(), 1);
        assert_eq!(parent[0].quantity, Quantity::from(1));
        return;
    }

    let expected_owners = if scheduled_expiry {
        vec![listing, owner]
    } else {
        vec![owner]
    };

    assert_eq!(accepted_owners, expected_owners);

    let [position] = closed.as_slice() else {
        panic!("expected one closed delivered option for the originating account");
    };

    assert_eq!(position.peak_qty, Quantity::from(1));
    assert_eq!(position.avg_px_open, dec!(150));
    assert_eq!(position.avg_px_close, Some(dec!(20)));
}

#[rstest]
#[case::early(true)]
#[case::scheduled(false)]
fn test_option_physical_delivery_rejects_expired_futures_style_option(#[case] early: bool) {
    let venue = Venue::from("IB");

    let expiry = if early {
        CALL_OPTION_EXPIRATION + 1_000_000_000
    } else {
        CALL_OPTION_EXPIRATION
    };

    let InstrumentAny::OptionContract(mut underlying) = option_contract(venue, expiry.into())
    else {
        unreachable!();
    };

    underlying.premium_style = Some(OptionPremiumStyle::FuturesStyle);
    let (mut engine, parent, id) = prepare_call_option_expiry_timer(
        "160.00",
        AccountType::Margin,
        OmsType::Netting,
        &underlying.into_any(),
        false,
    );

    if early {
        let close_time = (CALL_OPTION_EXPIRATION - 500).into();
        let mark_time = (CALL_OPTION_EXPIRATION - 250).into();

        let close = InstrumentClose::new(
            id,
            Price::from("0.00"),
            InstrumentCloseType::ContractExpired,
            close_time,
            close_time,
        );

        let late_mark = InstrumentClose::new(
            id,
            Price::from("160.00"),
            InstrumentCloseType::Settlement,
            mark_time,
            mark_time,
        );

        engine
            .add_data(
                vec![
                    Data::InstrumentClose(close),
                    Data::InstrumentClose(late_mark),
                ],
                None,
                true,
                true,
            )
            .unwrap();
    }

    engine
        .run(None, Some((CALL_OPTION_EXPIRATION + 1).into()), None, false)
        .unwrap();

    let cache = engine.kernel().cache.borrow();
    let positions = cache.positions_open(
        None,
        Some(&parent),
        None,
        Some(&AccountId::from("OPRA-001")),
        None,
    );

    let [position] = positions.as_slice() else {
        panic!("expected the parent option to remain open");
    };

    assert_eq!(position.quantity, Quantity::from(1));
    assert!(cache.orders(None, Some(&id), None, None, None).is_empty());
    assert!(
        cache
            .positions(None, Some(&id), None, None, None)
            .is_empty()
    );
    let listing = cache.account_for_venue(&venue).unwrap();

    let AccountAny::Margin(listing) = &*listing else {
        panic!("expected a listing margin account");
    };

    assert!(listing.option_variation(&id).is_none());
    assert_eq!(
        account_total(&engine, "OPRA", Currency::USD()),
        Some(Money::from("999490 USD"))
    );
    assert_eq!(
        account_total(&engine, "IB", Currency::USD()),
        Some(Money::from("1000000 USD"))
    );
}

#[rstest]
#[case::margin(AccountType::Margin, "999490 USD")]
#[case::cash(AccountType::Cash, "984490 USD")]
fn test_itm_option_expiry_timer_exercises_without_data_at_expiration(
    #[case] account_type: AccountType,
    #[case] expected_balance: &str,
    #[values(OmsType::Netting, OmsType::Hedging)] oms_type: OmsType,
) {
    let (engine, option_id, underlying_id) = run_call_option_expiry_timer(
        "160.00",
        2_000_001_000.into(),
        account_type,
        oms_type,
        &option_underlying_equity(Venue::from("IB")),
    );

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();
    let option_open = cache.positions_open(None, Some(&option_id), None, None, None);
    assert!(
        option_open.is_empty(),
        "expected option expiration timer to close the option position, found {}",
        option_open.len(),
    );

    let option_closed = cache.positions_closed(None, Some(&option_id), None, None, None);
    assert_eq!(option_closed.len(), 1);
    let closed = &option_closed[0];
    assert_eq!(closed.quantity, Quantity::zero(0));
    assert_eq!(closed.peak_qty, Quantity::from(1));
    assert_eq!(closed.avg_px_close, Some(dec!(0)));
    assert_eq!(closed.quote_currency, Currency::USD());
    assert_eq!(closed.settlement_currency, Currency::USD());
    assert_eq!(closed.realized_pnl, Some(Money::from("-510 USD")));

    let underlying_open = cache.positions_open(None, Some(&underlying_id), None, None, None);

    let expected_positions = if oms_type == OmsType::Hedging { 2 } else { 1 };
    assert_eq!(underlying_open.len(), expected_positions);
    let delivered = underlying_open
        .iter()
        .find(|position| position.account_id == closed.account_id)
        .expect("Expected delivery to the originating account");
    assert_eq!(delivered.instrument_id, InstrumentId::from("AAPL.IB"));
    assert_eq!(cache.oms_type(&closed.id), Some(oms_type));
    assert_eq!(cache.oms_type(&delivered.id), Some(oms_type));
    assert_eq!(delivered.account_id, closed.account_id);
    assert_eq!(delivered.entry, OrderSide::Buy);
    assert_eq!(delivered.quantity, Quantity::from(100));
    assert_eq!(delivered.avg_px_open, dec!(150));
    assert_eq!(delivered.quote_currency, Currency::USD());
    assert_eq!(delivered.settlement_currency, Currency::USD());
    assert_eq!(
        delivered.unrealized_pnl(Price::from("160.00")).unwrap(),
        Money::from("1000 USD"),
    );

    if oms_type == OmsType::Hedging {
        let existing = underlying_open
            .iter()
            .find(|position| position.account_id == AccountId::from("IB-001"))
            .expect("Expected the other account's position to remain open");
        assert_eq!(existing.strategy_id, closed.strategy_id);
        assert_eq!(cache.oms_type(&existing.id), Some(OmsType::Netting));
        assert_eq!(existing.quantity, Quantity::from(25));
        assert_eq!(existing.avg_px_open, dec!(155));
    }

    assert_eq!(
        cache.positions_open(None, None, None, None, None).len(),
        expected_positions
    );
    assert_eq!(
        account_total(&engine, "OPRA", Currency::USD()),
        Some(Money::from(expected_balance))
    );
}

#[rstest]
fn test_option_expiry_rejects_delivery_into_another_accounts_netting_position(
    #[values(false, true)] conflicting_delivery_in_same_batch: bool,
) {
    let underlying = option_underlying_equity(Venue::from("IB"));
    let (mut engine, option_id, underlying_id) = prepare_call_option_expiry_timer(
        "160.00",
        AccountType::Margin,
        OmsType::Hedging,
        &underlying,
        !conflicting_delivery_in_same_batch,
    );
    let expiration = CALL_OPTION_EXPIRATION;
    engine
        .run(
            Some((expiration - 3_000).into()),
            Some((expiration - 1).into()),
            None,
            true,
        )
        .unwrap();

    let cache = engine.kernel().cache();
    let option = cache
        .borrow()
        .positions_open(None, Some(&option_id), None, None, None)[0]
        .clone();
    assert_eq!(cache.borrow().oms_type(&option.id), Some(OmsType::Hedging));

    if conflicting_delivery_in_same_batch {
        let mut cache = cache.borrow_mut();
        let mut fill = option.events[0].clone();
        fill.position_id = Some(PositionId::from("OTHER-OPTION-POSITION"));
        fill.account_id = AccountId::from("IB-001");
        fill.client_order_id = ClientOrderId::from("OTHER-OPTION-OPEN");
        fill.trade_id = TradeId::from("OTHER-OPTION-TRADE");
        let position = Position::new(cache.instrument(&option_id).unwrap(), fill);
        cache
            .add_position_without_order(&position, OmsType::Hedging)
            .unwrap();
    }

    engine
        .kernel()
        .exec_engine
        .borrow_mut()
        .register_oms_type(option.strategy_id, OmsType::Netting);
    engine
        .run(None, Some((expiration + 1_000).into()), None, false)
        .unwrap();

    let cache = cache.borrow();
    let retained = cache.position(&option.id).unwrap();
    let existing = cache.positions_open(None, Some(&underlying_id), None, None, None);
    assert_eq!(retained.quantity, Quantity::from(1));

    if conflicting_delivery_in_same_batch {
        assert!(existing.is_empty());
        let competing = cache
            .position(&PositionId::from("OTHER-OPTION-POSITION"))
            .unwrap();
        assert_eq!(competing.quantity, Quantity::from(1));
    } else {
        assert_eq!(existing.len(), 1);
        assert_eq!(existing[0].account_id, AccountId::from("IB-001"));
        assert_eq!(existing[0].quantity, Quantity::from(25));
        assert_eq!(existing[0].avg_px_open, dec!(155));
    }

    assert_eq!(cache.orders(None, None, None, None, None).len(), 1);
}

#[rstest]
fn test_option_expiry_resolves_origin_account_after_opening_order_purge() {
    let underlying = option_underlying_equity(Venue::from("IB"));
    let (mut engine, option_id, underlying_id) = prepare_call_option_expiry_timer(
        "160.00",
        AccountType::Margin,
        OmsType::Hedging,
        &underlying,
        true,
    );
    let expiration = CALL_OPTION_EXPIRATION;
    engine
        .run(
            Some((expiration - 3_000).into()),
            Some((expiration - 1).into()),
            None,
            true,
        )
        .unwrap();

    let cache = engine.kernel().cache();

    let account_id = {
        let mut cache = cache.borrow_mut();
        let position =
            cache.positions_open_refs(None, Some(&option_id), None, None, None)[0].cloned();
        cache.purge_order(position.opening_order_id, false).unwrap();
        assert!(cache.client_id(&position.opening_order_id).is_none());
        cache.add_client_route(ClientId::from("IB"), option_id.venue);
        position.account_id
    };

    let delivery_client = ClientId::from("IB-HEDGE");
    engine
        .kernel()
        .exec_engine
        .borrow_mut()
        .register_client(Box::new(StubExecutionClient::new(
            delivery_client,
            account_id,
            underlying_id.venue,
            OmsType::Hedging,
            None,
        )))
        .unwrap();

    engine
        .run(None, Some((expiration + 1_000).into()), None, false)
        .unwrap();

    let cache = cache.borrow();
    let delivered = cache.positions_open(None, Some(&underlying_id), None, Some(&account_id), None);
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].quantity, Quantity::from(100));
    assert_eq!(delivered[0].avg_px_open, dec!(150));
    assert_eq!(cache.oms_type(&delivered[0].id), Some(OmsType::Hedging));
    assert_eq!(
        cache.client_id(&delivered[0].opening_order_id),
        Some(&delivery_client)
    );
    assert!(
        cache
            .positions_open(None, Some(&option_id), None, None, None)
            .is_empty()
    );
}

fn prepare_futures_option(
    kind: OptionKind,
    underlying: InstrumentId,
    use_settlement: bool,
) -> (BacktestEngine, InstrumentId) {
    let venue = Venue::from("SIM");
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let mut add_venue = |id| {
        engine
            .add_venue(
                SimulatedVenueConfig::builder()
                    .venue(id)
                    .use_futures_settlement_for_exercise(id == venue && use_settlement)
                    .oms_type(OmsType::Netting)
                    .account_type(AccountType::Margin)
                    .book_type(BookType::L1_MBP)
                    .starting_balances(vec![Money::from("1_000_000 USD")])
                    .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                    .build()
                    .unwrap(),
            )
            .unwrap();
    };
    add_venue(venue);
    if underlying.venue != venue {
        add_venue(underlying.venue);
    }

    let expiry = CALL_OPTION_EXPIRATION;
    let mut future = futures_contract_es(Some(0.into()), Some((expiry + 1_000).into()));
    future.id = underlying;
    future.multiplier = Quantity::from(100);
    let InstrumentAny::OptionContract(mut option) = option_contract(venue, expiry.into()) else {
        unreachable!();
    };

    option.asset_class = future.asset_class;
    option.underlying = future.underlying;
    option.underlying_instrument_id = Some(underlying);
    option.option_kind = kind;
    let id = option.id;
    engine.add_instrument(&future.into_any()).unwrap();
    engine.add_instrument(&option.into()).unwrap();
    engine
        .add_strategy(OpenOptionOnQuote::new(id, Quantity::from(1)))
        .unwrap();

    (engine, id)
}

#[rstest]
#[case::exercise_call(
    OptionKind::Call,
    Some("140"),
    Some("160"),
    0,
    Some(PositionSide::Long)
)]
#[case::exercise_put(
    OptionKind::Put,
    Some("160"),
    Some("140"),
    0,
    Some(PositionSide::Short)
)]
#[case::let_expire(
    OptionKind::Call,
    Some("160"),
    Some("140"),
    0,
    Some(PositionSide::Flat)
)]
#[case::at_strike(OptionKind::Put, Some("140"), Some("150"), 0, Some(PositionSide::Flat))]
#[case::no_trade(OptionKind::Call, None, Some("160"), 0, Some(PositionSide::Long))]
#[case::negative(OptionKind::Put, None, Some("-37"), 0, Some(PositionSide::Short))]
#[case::missing(OptionKind::Call, Some("160"), None, 0, None)]
#[case::previous(OptionKind::Call, Some("160"), Some("165"), -1, None)]
#[case::later(OptionKind::Call, Some("160"), Some("165"), 1, None)]
fn test_futures_option_exercise_price(
    #[case] kind: OptionKind,
    #[case] last: Option<&str>,
    #[case] settlement: Option<&str>,
    #[case] offset: i64,
    #[case] expected: Option<PositionSide>,
) {
    let expiry = CALL_OPTION_EXPIRATION;
    let underlying_id = InstrumentId::from("FUTURE.SIM");
    let (mut engine, id) = prepare_futures_option(kind, underlying_id, true);
    let mut data = vec![quote_with_size(id, "5.00", "5.10", "1", expiry - 100)];

    if let Some(last) = last {
        data.push(trade(underlying_id, last, "1", expiry - 50));
    }

    if let Some(price) = settlement {
        let ts = expiry.checked_add_signed(offset).unwrap().into();
        data.push(Data::InstrumentClose(InstrumentClose::new(
            underlying_id,
            Price::from(price),
            InstrumentCloseType::Settlement,
            ts,
            ts,
        )));
    }

    engine.add_data(data, None, true, true).unwrap();
    engine
        .run(None, Some((expiry + 2).into()), None, false)
        .unwrap();

    let cache = engine.kernel().cache.borrow();
    let open = cache.positions_open_refs(None, Some(&id), None, None, None);
    let closed = cache.positions_closed_refs(None, Some(&id), None, None, None);
    let delivered = cache.positions_open_refs(None, Some(&underlying_id), None, None, None);

    assert_eq!(open.len(), usize::from(expected.is_none()));
    assert_eq!(closed.len(), usize::from(expected.is_some()));
    if let Some(position) = closed.first() {
        assert_eq!(position.avg_px_close, Some(Decimal::ZERO));
    }

    match expected {
        None | Some(PositionSide::Flat) => assert!(delivered.is_empty()),
        Some(side) => {
            assert_eq!(delivered.len(), 1);
            assert_eq!(delivered[0].quantity, Quantity::from(1));
            assert_eq!(delivered[0].side, side);
            assert_eq!(delivered[0].avg_px_open, dec!(150));
        }
    }
}

#[rstest]
#[case::scheduled(false, 0)]
#[case::delayed(false, 10)]
#[case::early(true, 0)]
#[case::early_delayed(true, 10)]
fn test_futures_option_exercise_timing(
    #[case] early: bool,
    #[case] delay: u64,
    #[values("FUTURE.SIM", "FUTURE.CME")] symbol: &str,
) {
    let underlying = InstrumentId::from(symbol);
    let (mut engine, id) = prepare_futures_option(OptionKind::Call, underlying, true);
    let expiry = CALL_OPTION_EXPIRATION - if early { 20 } else { 0 };
    let received = expiry + delay;
    let mut data = vec![
        quote_with_size(id, "5.00", "5.10", "1", expiry - 100),
        trade(underlying, "140.00", "1", expiry - 50),
    ];

    if early {
        data.push(Data::InstrumentClose(InstrumentClose::new(
            id,
            Price::from("0.00"),
            InstrumentCloseType::ContractExpired,
            expiry.into(),
            expiry.into(),
        )));
    } else {
        data.push(quote_with_size(id, "4.00", "4.10", "1", expiry));
    }

    let settlement = InstrumentClose::new(
        underlying,
        Price::from("160.00"),
        InstrumentCloseType::Settlement,
        expiry.into(),
        received.into(),
    );
    data.push(Data::InstrumentClose(settlement));
    data.push(Data::InstrumentClose(InstrumentClose {
        ts_init: (received + 1).into(),
        ..settlement
    }));

    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let closed = cache.positions_closed_refs(None, Some(&id), None, None, None);
    let delivered = cache.positions_open_refs(None, Some(&underlying), None, None, None);
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].ts_closed, Some(received.into()));
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].ts_opened, received);
    assert_eq!(delivered[0].quantity, Quantity::from(1));
    assert_eq!(delivered[0].avg_px_open, dec!(150));
}

#[rstest]
#[case::trade_based(false, InstrumentCloseType::Settlement, Price::from("140"), 0, true)]
#[case::session(true, InstrumentCloseType::EndOfSession, Price::from("160"), 0, false)]
#[case::invalid(true, InstrumentCloseType::Settlement, ERROR_PRICE, 0, false)]
#[case::premature(true, InstrumentCloseType::Settlement, Price::from("160"), 1, false)]
fn test_futures_option_exercise_source(
    #[case] use_settlement: bool,
    #[case] close_type: InstrumentCloseType,
    #[case] price: Price,
    #[case] lead: u64,
    #[case] delivered: bool,
) {
    let underlying = InstrumentId::from("FUTURE.SIM");
    let (mut engine, id) = prepare_futures_option(OptionKind::Call, underlying, use_settlement);
    let expiry = CALL_OPTION_EXPIRATION;
    let data = vec![
        quote_with_size(id, "5.00", "5.10", "1", expiry - 100),
        trade(underlying, "160.00", "1", expiry - 50),
        Data::InstrumentClose(InstrumentClose::new(
            underlying,
            price,
            close_type,
            expiry.into(),
            (expiry - lead).into(),
        )),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, Some(expiry.into()), None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    assert_eq!(
        cache.has_positions_open(None, Some(&id), None, None, None),
        !delivered
    );
    assert_eq!(
        cache.has_positions_open(None, Some(&underlying), None, None, None),
        delivered
    );
}

#[rstest]
fn test_futures_option_exercise_backfill_preserves_latest_close() {
    let underlying = InstrumentId::from("FUTURE.CME");
    let (mut engine, id) = prepare_futures_option(OptionKind::Call, underlying, true);
    let expiry = CALL_OPTION_EXPIRATION;
    let later = InstrumentClose::new(
        underlying,
        Price::from("140.00"),
        InstrumentCloseType::Settlement,
        (expiry + 1).into(),
        (expiry + 1).into(),
    );
    let data = vec![
        quote_with_size(id, "5.00", "5.10", "1", expiry - 100),
        Data::InstrumentClose(later),
        Data::InstrumentClose(InstrumentClose {
            close_price: Price::from("160.00"),
            ts_event: expiry.into(),
            ts_init: (expiry + 2).into(),
            ..later
        }),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let delivered = cache.positions_open_refs(None, Some(&underlying), None, None, None);
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].ts_opened, expiry + 2);
    assert_eq!(cache.instrument_close(&underlying), Some(&later));
}

#[rstest]
#[case::late_option_notice(true, 1)]
#[case::early_future_expiry(false, 0)]
#[case::at_future_expiry(false, 1_000)]
fn test_futures_option_exercise_rejects_invalid_expiry(
    #[case] option_notice: bool,
    #[case] delay: u64,
) {
    let underlying = InstrumentId::from("FUTURE.CME");
    let (mut engine, id) = prepare_futures_option(OptionKind::Call, underlying, true);
    let expiry = CALL_OPTION_EXPIRATION;
    let mut data = vec![quote_with_size(id, "5.00", "5.10", "1", expiry - 100)];

    if delay < 1_000 {
        let ts = if option_notice {
            expiry + 1
        } else {
            expiry - 10
        };
        data.push(Data::InstrumentClose(InstrumentClose::new(
            if option_notice { id } else { underlying },
            Price::from("0.00"),
            InstrumentCloseType::ContractExpired,
            ts.into(),
            ts.into(),
        )));
    }

    data.push(Data::InstrumentClose(InstrumentClose::new(
        underlying,
        Price::from("160.00"),
        InstrumentCloseType::Settlement,
        (expiry + u64::from(option_notice)).into(),
        (expiry + delay).into(),
    )));
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    assert!(cache.has_positions_open(None, Some(&id), None, None, None));
    assert!(
        cache
            .positions_refs(None, Some(&underlying), None, None, None)
            .is_empty()
    );
}

#[rstest]
fn test_futures_option_exercise_rejects_conflicting_prices(#[values(false, true)] backfill: bool) {
    let underlying = InstrumentId::from("FUTURE.SIM");
    let (mut engine, id) = prepare_futures_option(OptionKind::Call, underlying, true);
    let expiry = CALL_OPTION_EXPIRATION;
    let mark = InstrumentClose::new(
        underlying,
        Price::from("160.00"),
        InstrumentCloseType::Settlement,
        expiry.into(),
        expiry.into(),
    );
    let mut data = vec![quote_with_size(id, "5.00", "5.10", "1", expiry - 100)];

    if backfill {
        data.push(Data::InstrumentClose(InstrumentClose {
            ts_event: (expiry + 1).into(),
            ts_init: (expiry + 1).into(),
            ..mark
        }));
    }

    for price in ["160.00", "140.00"] {
        data.push(Data::InstrumentClose(InstrumentClose {
            close_price: Price::from(price),
            ts_init: (expiry + if backfill { 2 } else { 0 }).into(),
            ..mark
        }));
    }

    engine.add_data(data, None, true, true).unwrap();
    let error = engine.run(None, None, None, false).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Conflicting futures settlement prices")
    );
}

#[rstest]
fn test_futures_option_exercise_ignores_unrelated_future() {
    let (mut engine, id) =
        prepare_futures_option(OptionKind::Call, InstrumentId::from("FUTURE.CME"), true);
    let expiry = CALL_OPTION_EXPIRATION;
    let mut other = futures_contract_es(Some(0.into()), Some((expiry + 1_000).into()));
    other.id = InstrumentId::from("OTHER.CME");
    let other_id = other.id;
    engine.add_instrument(&other.into_any()).unwrap();

    let mut data = vec![quote_with_size(id, "5.00", "5.10", "1", expiry - 100)];

    for price in ["160.00", "140.00"] {
        data.push(Data::InstrumentClose(InstrumentClose::new(
            other_id,
            Price::from(price),
            InstrumentCloseType::Settlement,
            expiry.into(),
            expiry.into(),
        )));
    }

    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();
    let cache = engine.kernel().cache.borrow();
    assert!(cache.has_positions_open(None, Some(&id), None, None, None));
    assert!(cache.instrument_close(&other_id).is_none());
}

#[rstest]
#[case::notice_first(false, 0)]
#[case::mark_first(true, 0)]
#[case::late_notice(true, 1)]
#[case::intervening_mark(true, 2)]
fn test_futures_option_exercise_early_notice_and_backfill(
    #[case] mark_first: bool,
    #[case] notice_delay: u64,
) {
    let future = InstrumentId::from("FUTURE.CME");
    let (mut engine, id) = prepare_futures_option(OptionKind::Call, future, true);
    let early = CALL_OPTION_EXPIRATION - 20;
    let received = early + 2;
    let later = InstrumentClose::new(
        future,
        Price::from("140.00"),
        InstrumentCloseType::Settlement,
        (early + 1).into(),
        (early + 1).into(),
    );
    let notice = Data::InstrumentClose(InstrumentClose::new(
        id,
        Price::from("0.00"),
        InstrumentCloseType::ContractExpired,
        early.into(),
        (received + notice_delay).into(),
    ));
    let backfill = Data::InstrumentClose(InstrumentClose {
        close_price: Price::from("160.00"),
        ts_event: early.into(),
        ts_init: received.into(),
        ..later
    });
    let mut data = vec![
        quote_with_size(id, "5.00", "5.10", "1", early - 100),
        Data::InstrumentClose(later),
        notice,
        backfill,
    ];

    if mark_first {
        data.swap(2, 3);
    }

    let mut latest = later;
    if notice_delay > 1 {
        latest.ts_event = received.into();
        latest.ts_init = (received + 1).into();
        data.insert(3, Data::InstrumentClose(latest));
    }

    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();
    let cache = engine.kernel().cache.borrow();
    let delivered = cache.positions_open_refs(None, Some(&future), None, None, None);
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].ts_opened, received + notice_delay);
    assert_eq!(cache.instrument_close(&future), Some(&latest));
}

#[rstest]
#[case::out_of_the_money("140.00", true)]
#[case::in_the_money("160.00", false)]
fn test_futures_option_exercise_after_future_expires(
    #[case] price: &str,
    #[case] can_close: bool,
    #[values(false, true)] mark_first: bool,
    #[values(0, 1_000)] delay: u64,
    #[values("FUTURE.SIM", "FUTURE.CME")] symbol: &str,
) {
    let future = InstrumentId::from(symbol);
    let (mut engine, id) = prepare_futures_option(OptionKind::Call, future, true);
    let expiry = CALL_OPTION_EXPIRATION;
    let received = expiry + delay;
    let terminal = InstrumentClose::new(
        future,
        Price::from("0.00"),
        InstrumentCloseType::ContractExpired,
        received.into(),
        received.into(),
    );
    let mut data = vec![
        quote_with_size(id, "5.00", "5.10", "1", expiry - 100),
        Data::InstrumentClose(terminal),
        Data::InstrumentClose(InstrumentClose::new(
            future,
            Price::from(price),
            InstrumentCloseType::Settlement,
            expiry.into(),
            received.into(),
        )),
    ];

    if mark_first {
        data.swap(1, 2);
    }

    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();
    let cache = engine.kernel().cache.borrow();
    let closed = cache.positions_closed_refs(None, Some(&id), None, None, None);
    if can_close {
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].ts_closed, Some(received.into()));
    } else {
        assert!(closed.is_empty());
        assert!(cache.has_positions_open(None, Some(&id), None, None, None));
    }
    assert!(
        cache
            .positions_refs(None, Some(&future), None, None, None)
            .is_empty()
    );
    assert_eq!(cache.instrument_expiry_close(&future), Some(&terminal));
}

#[rstest]
fn test_option_expiry_rejects_futures_delivery_to_cash_account() {
    let underlying = InstrumentAny::FuturesContract(futures_contract_es(
        Some(UnixNanos::default()),
        Some(3_000_000_000.into()),
    ));
    let (engine, option_id, underlying_id) = run_call_option_expiry_timer(
        "160.00",
        2_000_001_000.into(),
        AccountType::Cash,
        OmsType::Netting,
        &underlying,
    );

    let cache = engine.kernel().cache.borrow();
    let open = cache.positions_open(None, Some(&option_id), None, None, None);
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].quantity, Quantity::from(1));
    assert!(
        cache
            .positions(None, Some(&underlying_id), None, None, None)
            .is_empty()
    );
    assert_eq!(cache.orders(None, None, None, None, None).len(), 1);
    assert_eq!(
        account_total(&engine, "OPRA", Currency::USD()),
        Some(Money::from("999490 USD"))
    );
}

#[rstest]
fn test_option_expiry_timer_runs_when_end_equals_expiration() {
    let expiration_ns = UnixNanos::from(2_000_000_000_u64);
    let (engine, option_id, underlying_id) = run_call_option_expiry_timer(
        "140.00",
        expiration_ns,
        AccountType::Margin,
        OmsType::Netting,
        &option_underlying_equity(Venue::from("IB")),
    );

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();
    let option_open = cache.positions_open(None, Some(&option_id), None, None, None);
    assert!(
        option_open.is_empty(),
        "expected option position to close at exact backtest end, found {}",
        option_open.len(),
    );

    let option_closed = cache.positions_closed(None, Some(&option_id), None, None, None);
    assert_eq!(option_closed.len(), 1);

    let underlying_open = cache.positions_open(None, Some(&underlying_id), None, None, None);
    assert!(
        underlying_open.is_empty(),
        "expected no underlying position for OTM expiry, found {}",
        underlying_open.len(),
    );
}

#[rstest]
fn test_instruments_with_same_expiration_share_expiry_timer() {
    let venue = Venue::from("OPRA");
    let expiration_ns = UnixNanos::from(2_000_000_000_u64);
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let option = option_contract(venue, expiration_ns);
    let mut other_option = option_contract(venue, expiration_ns);
    if let InstrumentAny::OptionContract(option) = &mut other_option {
        option.id = InstrumentId::from(format!("AAPL240315C00155000.{venue}").as_str());
        option.raw_symbol = Symbol::from("AAPL240315C00155000");
        option.strike_price = Price::from("155.00");
    }

    engine.add_instrument(&option).unwrap();
    engine.add_instrument(&other_option).unwrap();

    let expiry_timer_names: Vec<String> = engine
        .kernel()
        .clock
        .borrow()
        .timer_names()
        .into_iter()
        .filter(|name| name.starts_with("INSTRUMENT-EXPIRATION:"))
        .map(ToString::to_string)
        .collect();

    assert_eq!(
        expiry_timer_names,
        vec![format!("INSTRUMENT-EXPIRATION:{venue}:{expiration_ns}")],
    );
}

#[rstest]
fn test_add_instrument_with_changed_expiration_is_rejected() {
    let venue = Venue::from("OPRA");
    let original_expiration_ns = UnixNanos::from(2_000_000_000_u64);
    let updated_expiration_ns = UnixNanos::from(3_000_000_000_u64);
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let option = option_contract(venue, original_expiration_ns);
    let updated_option = option_contract(venue, updated_expiration_ns);

    engine.add_instrument(&option).unwrap();
    let result = engine.add_instrument(&updated_option);
    engine.add_instrument(&option).unwrap();

    assert_eq!(
        result.unwrap_err().to_string(),
        format!(
            "Instrument {} is already registered with a different definition",
            option.id()
        )
    );
    let expiry_timer_names: Vec<String> = engine
        .kernel()
        .clock
        .borrow()
        .timer_names()
        .into_iter()
        .filter(|name| name.starts_with("INSTRUMENT-EXPIRATION:"))
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        expiry_timer_names,
        vec![format!(
            "INSTRUMENT-EXPIRATION:{venue}:{original_expiration_ns}"
        )],
    );
    let cached_expiration_ns = engine
        .kernel()
        .cache
        .borrow()
        .instrument(&option.id())
        .unwrap()
        .expiration_ns();
    assert_eq!(cached_expiration_ns, Some(original_expiration_ns));
}

const CALL_OPTION_EXPIRATION: u64 = 2_000_000_000;

fn run_call_option_expiry_timer(
    underlying_price: &str,
    end_ns: UnixNanos,
    account_type: AccountType,
    oms_type: OmsType,
    underlying: &InstrumentAny,
) -> (BacktestEngine, InstrumentId, InstrumentId) {
    let (mut engine, option_id, underlying_id) = prepare_call_option_expiry_timer(
        underlying_price,
        account_type,
        oms_type,
        underlying,
        oms_type == OmsType::Hedging,
    );
    engine
        .run(
            Some((CALL_OPTION_EXPIRATION - 3_000).into()),
            Some(end_ns),
            None,
            false,
        )
        .unwrap();
    (engine, option_id, underlying_id)
}

fn prepare_call_option_expiry_timer(
    underlying_price: &str,
    account_type: AccountType,
    oms_type: OmsType,
    underlying: &InstrumentAny,
    seed_netting_position: bool,
) -> (BacktestEngine, InstrumentId, InstrumentId) {
    let venue = Venue::from("OPRA");
    let expiration_ns = UnixNanos::from(CALL_OPTION_EXPIRATION);
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(oms_type)
                .account_type(account_type)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let underlying_venue = underlying.id().venue;
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(underlying_venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    let decoy = option_underlying_equity(venue);
    let underlying_id = underlying.id();

    let InstrumentAny::OptionContract(mut option) = option_contract(venue, expiration_ns) else {
        unreachable!();
    };

    option.underlying_instrument_id = Some(underlying_id);
    let option_id = option.id;
    engine.add_instrument(underlying).unwrap();
    engine.add_instrument(&decoy).unwrap();
    engine.add_instrument(&option.into()).unwrap();
    let strategy = OpenOptionOnQuote::new(option_id, Quantity::from(1));
    if seed_netting_position {
        let strategy_id = strategy.strategy_id().unwrap();
        let position_id = PositionId::from(format!("{underlying_id}-{strategy_id}").as_str());

        let position = Position::new(
            underlying,
            OrderFilled::new(
                engine.trader_id(),
                strategy_id,
                underlying_id,
                ClientOrderId::from("UNDERLYING-NETTING"),
                "UNDERLYING-NETTING".into(),
                AccountId::from(format!("{underlying_venue}-001").as_str()),
                TradeId::from("UNDERLYING-NETTING"),
                OrderSide::Buy,
                OrderType::Market,
                Quantity::from(25),
                Price::from("155.00"),
                Currency::USD(),
                LiquiditySide::Taker,
                UUID4::new(),
                0.into(),
                0.into(),
                false,
                Some(position_id),
                Some(Money::from("0 USD")),
                None,
                None,
            ),
        );

        engine
            .kernel()
            .cache
            .borrow_mut()
            .add_position_without_order(&position, OmsType::Netting)
            .unwrap();
    }

    engine.add_strategy(strategy).unwrap();

    let data = vec![
        quote_with_size(
            option_id,
            "5.00",
            "5.10",
            "1",
            expiration_ns.as_u64() - 2_000,
        ),
        trade(decoy.id(), "145.00", "100", expiration_ns.as_u64() - 1_500),
        trade(
            underlying_id,
            underlying_price,
            "100",
            expiration_ns.as_u64() - 1_000,
        ),
    ];
    engine.add_data(data, None, true, true).unwrap();

    (engine, option_id, underlying_id)
}

#[rstest]
fn test_add_venue_with_queue_position(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let config = BacktestEngineConfig::default();
    let mut engine = BacktestEngine::new(config).unwrap();

    let result = engine.add_venue(
        SimulatedVenueConfig::builder()
            .venue(Venue::from("BINANCE"))
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![Money::from("1_000_000 USDT")])
            .queue_position(true)
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build()
            .unwrap(),
    );
    assert!(result.is_ok());

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)];
    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();
    assert_eq!(engine.get_result().iterations, 1);
}

// Submits a limit, or a stop-limit triggered at the touch on the last price, and amends its limit
// to the touch in the same callback
struct AmendToTouchOnQuote {
    core: StrategyCore,
    instrument_id: InstrumentId,
    side: OrderSide,
    // The resting limit and the touch on the order's side
    prices: (Price, Price),
    with_trigger: bool,
    submitted: bool,
    fills: Rc<RefCell<Vec<OrderFilled>>>,
}

impl AmendToTouchOnQuote {
    fn new(
        instrument_id: InstrumentId,
        side: OrderSide,
        prices: (Price, Price),
        with_trigger: bool,
        fills: Rc<RefCell<Vec<OrderFilled>>>,
    ) -> Self {
        Self {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("AMEND-TOUCH-001")),
                order_id_tag: Some("001".to_string()),
                ..Default::default()
            }),
            instrument_id,
            side,
            prices,
            with_trigger,
            submitted: false,
            fills,
        }
    }
}

nautilus_strategy!(AmendToTouchOnQuote, {
    fn on_order_filled(&mut self, event: &OrderFilled) {
        self.fills.borrow_mut().push(event.clone());
    }
});

impl Debug for AmendToTouchOnQuote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(AmendToTouchOnQuote)).finish()
    }
}

impl DataActor for AmendToTouchOnQuote {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        if self.submitted {
            return Ok(());
        }
        self.submitted = true;

        let (resting, touch) = self.prices;
        let quantity = Quantity::from("1.000");
        let client_order_id = ClientOrderId::from("O-AMEND-TOUCH");

        let order = if self.with_trigger {
            self.order()
                .stop_limit()
                .instrument_id(self.instrument_id)
                .order_side(self.side)
                .quantity(quantity)
                .price(resting)
                .trigger_price(touch)
                .trigger_type(TriggerType::LastPrice)
                .client_order_id(client_order_id)
                .call()
        } else {
            self.order()
                .limit()
                .instrument_id(self.instrument_id)
                .order_side(self.side)
                .quantity(quantity)
                .price(resting)
                .client_order_id(client_order_id)
                .call()
        };
        self.submit_order(order, None, None, None)?;
        self.modify_order(client_order_id, None, Some(touch), None, None, None)
    }
}

// An order amended in the callback that submits it queues at its new limit only while it rests in
// the book as a limit. Through the message queue the amend reaches the engine after
// `OrderAccepted` reaches the cache, and without it before. A limit amended to the touch waits
// behind the 10 displayed there and fills once they have traded. An untriggered stop-limit amended
// to a limit at the touch does not rest in the book, so the trade that triggers it fills it. Each
// case is (side, (resting limit, touch on the order's side), aggressor)
#[rstest]
#[case::buy(OrderSide::Buy, ("99.00", "100.00"), AggressorSide::Sell)]
#[case::sell(OrderSide::Sell, ("102.00", "101.00"), AggressorSide::Buy)]
fn test_queue_position_after_amend_in_submit_callback(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] side: OrderSide,
    #[case] prices: (&str, &str),
    #[case] aggressor_side: AggressorSide,
    #[values(false, true)] with_trigger: bool,
    #[values(false, true)] use_message_queue: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(instrument_id.venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USDT")])
                .bar_execution(false)
                .trade_execution(true)
                .queue_position(true)
                .use_message_queue(use_message_queue)
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    engine.add_instrument(&instrument).unwrap();

    let (resting, touch) = prices;
    let touch = Price::from(touch);
    let fills = Rc::new(RefCell::new(Vec::new()));
    engine
        .add_strategy(AmendToTouchOnQuote::new(
            instrument_id,
            side,
            (Price::from(resting), touch),
            with_trigger,
            Rc::clone(&fills),
        ))
        .unwrap();

    let ts = |second: u64| UnixNanos::from(second * 1_000_000_000);
    let size = Quantity::from("10.000");
    let trade = |second: u64, quantity: &str| {
        Data::Trade(TradeTick::new(
            instrument_id,
            touch,
            Quantity::from(quantity),
            aggressor_side,
            TradeId::new(format!("T-{second}")),
            ts(second),
            ts(second),
        ))
    };
    let data = vec![
        Data::Quote(QuoteTick::new(
            instrument_id,
            Price::from("100.00"),
            Price::from("101.00"),
            size,
            size,
            ts(1),
            ts(1),
        )),
        trade(2, "5.000"),
        trade(3, "10.000"),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let fill_second = if with_trigger { 2 } else { 3 };
    let actual: Vec<_> = fills
        .borrow()
        .iter()
        .map(|fill| (fill.last_px, fill.last_qty, fill.ts_event))
        .collect();
    assert_eq!(
        actual,
        vec![(touch, Quantity::from("1.000"), ts(fill_second))]
    );
}

struct CloseOnStop {
    core: StrategyCore,
    instrument_id: InstrumentId,
    trade_size: Quantity,
    opened: bool,
    finalize_on_close: bool,
}

impl CloseOnStop {
    fn new(instrument_id: InstrumentId, trade_size: Quantity) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("CLOSE-ON-STOP-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            trade_size,
            opened: false,
            finalize_on_close: false,
        }
    }
}

nautilus_strategy!(CloseOnStop, {
    fn on_position_closed(&mut self, _event: PositionClosed) {
        if self.finalize_on_close && self.is_exiting() {
            self.finalize_market_exit();
        }
    }
});

impl Debug for CloseOnStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(CloseOnStop)).finish()
    }
}

impl DataActor for CloseOnStop {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        self.close_all_positions(self.instrument_id, None, None, None, None, None, None, None)
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        if self.opened {
            return Ok(());
        }
        self.opened = true;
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

struct CancelAllSeeder {
    core: StrategyCore,
    orders: Vec<(InstrumentId, OrderSide)>,
    submitted: Vec<bool>,
    recorded: Rc<RefCell<Vec<ClientOrderId>>>,
}

impl CancelAllSeeder {
    fn new(
        orders: Vec<(InstrumentId, OrderSide)>,
        recorded: Rc<RefCell<Vec<ClientOrderId>>>,
    ) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("CANCEL-SEEDER-001")),
            order_id_tag: Some("701".to_string()),
            ..Default::default()
        };
        let submitted = vec![false; orders.len()];
        Self {
            core: StrategyCore::new(config),
            orders,
            submitted,
            recorded,
        }
    }

    fn submit_resting_order(
        &mut self,
        index: usize,
        instrument_id: InstrumentId,
        side: OrderSide,
    ) -> anyhow::Result<()> {
        let price = match side {
            OrderSide::Buy => Price::from("900.00"),
            OrderSide::Sell => Price::from("1100.00"),
        };

        let order = self
            .order()
            .limit()
            .instrument_id(instrument_id)
            .order_side(side)
            .quantity(Quantity::from("1.000"))
            .price(price)
            .call();
        self.recorded.borrow_mut().push(order.client_order_id());
        self.submit_order(order, None, None, None)?;
        self.submitted[index] = true;
        Ok(())
    }
}

nautilus_strategy!(CancelAllSeeder);

impl Debug for CancelAllSeeder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(CancelAllSeeder)).finish()
    }
}

impl DataActor for CancelAllSeeder {
    fn on_start(&mut self) -> anyhow::Result<()> {
        let mut instrument_ids: Vec<_> = self
            .orders
            .iter()
            .map(|(instrument_id, _)| *instrument_id)
            .collect();
        instrument_ids.sort_unstable();
        instrument_ids.dedup();

        for instrument_id in instrument_ids {
            self.subscribe_quotes(instrument_id, None, None);
        }
        Ok(())
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        let pending: Vec<_> = self
            .orders
            .iter()
            .enumerate()
            .filter(|(index, (instrument_id, _))| {
                !self.submitted[*index] && *instrument_id == quote.instrument_id
            })
            .map(|(index, (instrument_id, side))| (index, *instrument_id, *side))
            .collect();

        for (index, instrument_id, side) in pending {
            self.submit_resting_order(index, instrument_id, side)?;
        }
        Ok(())
    }
}

struct CancelAllCaller {
    core: StrategyCore,
    instrument_id: InstrumentId,
    order_sides: Vec<OrderSide>,
    cancel_side: Option<OrderSide>,
    strategy_only: bool,
    quote_count: usize,
    recorded: Rc<RefCell<Vec<ClientOrderId>>>,
}

impl CancelAllCaller {
    fn new(
        instrument_id: InstrumentId,
        order_sides: Vec<OrderSide>,
        cancel_side: Option<OrderSide>,
        strategy_only: bool,
        recorded: Rc<RefCell<Vec<ClientOrderId>>>,
    ) -> Self {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("CANCEL-CALLER-001")),
            order_id_tag: Some("702".to_string()),
            ..Default::default()
        };
        Self {
            core: StrategyCore::new(config),
            instrument_id,
            order_sides,
            cancel_side,
            strategy_only,
            quote_count: 0,
            recorded,
        }
    }

    fn submit_resting_order(&mut self, side: OrderSide) -> anyhow::Result<()> {
        let price = match side {
            OrderSide::Buy => Price::from("900.00"),
            OrderSide::Sell => Price::from("1100.00"),
        };

        let order = self
            .order()
            .limit()
            .instrument_id(self.instrument_id)
            .order_side(side)
            .quantity(Quantity::from("1.000"))
            .price(price)
            .call();
        self.recorded.borrow_mut().push(order.client_order_id());
        self.submit_order(order, None, None, None)
    }
}

nautilus_strategy!(CancelAllCaller);

impl Debug for CancelAllCaller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(CancelAllCaller)).finish()
    }
}

impl DataActor for CancelAllCaller {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        if quote.instrument_id != self.instrument_id {
            return Ok(());
        }

        self.quote_count += 1;
        if self.quote_count == 1 {
            for side in self.order_sides.clone() {
                self.submit_resting_order(side)?;
            }
        } else if self.quote_count == 2 {
            self.cancel_all_orders(
                self.instrument_id,
                self.cancel_side,
                None,
                self.strategy_only,
                None,
            )?;
        }
        Ok(())
    }
}

#[rstest]
#[case(true, None, true)]
#[case(true, Some(OrderSide::Buy), false)]
#[case(false, None, false)]
#[case(false, Some(OrderSide::Buy), true)]
#[case(false, Some(OrderSide::Sell), false)]
fn test_cancel_all_orders_scope_matrix(
    #[case] strategy_only: bool,
    #[case] cancel_side: Option<OrderSide>,
    #[case] caller_present: bool,
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let mut engine = create_engine();
    let target = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let target_id = target.id();
    let mut other = crypto_perpetual_ethusdt;
    other.id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    other.raw_symbol = Symbol::from("BTCUSDT");
    let other = InstrumentAny::CryptoPerpetual(other);
    let other_id = other.id();
    engine.add_instrument(&target).unwrap();
    engine.add_instrument(&other).unwrap();

    let sibling_ids = Rc::new(RefCell::new(Vec::new()));
    let caller_ids = Rc::new(RefCell::new(Vec::new()));
    engine
        .add_strategy(CancelAllSeeder::new(
            vec![
                (target_id, OrderSide::Buy),
                (target_id, OrderSide::Sell),
                (other_id, OrderSide::Buy),
            ],
            Rc::clone(&sibling_ids),
        ))
        .unwrap();
    engine
        .add_strategy(CancelAllCaller::new(
            target_id,
            caller_present
                .then_some(OrderSide::Buy)
                .into_iter()
                .collect(),
            cancel_side,
            strategy_only,
            Rc::clone(&caller_ids),
        ))
        .unwrap();

    engine
        .add_data(
            vec![
                quote(other_id, "1000.00", "1001.00", 1_000_000_000),
                quote(target_id, "1000.00", "1001.00", 2_000_000_000),
                quote(target_id, "1000.00", "1001.00", 3_000_000_000),
            ],
            None,
            true,
            true,
        )
        .unwrap();
    engine.run(None, None, None, false).unwrap();

    let sibling_ids = sibling_ids.borrow();
    let caller_ids = caller_ids.borrow();
    assert_eq!(sibling_ids.len(), 3);
    assert_eq!(caller_ids.len(), usize::from(caller_present));
    let cache = engine.kernel().cache.borrow();
    let side_matches = |order_side| cancel_side.is_none_or(|side| order_side == side);
    let mut expected_canceled: Vec<ClientOrderId> = if strategy_only {
        caller_ids
            .iter()
            .copied()
            .filter(|client_order_id| {
                side_matches(cache.order(client_order_id).unwrap().order_side())
            })
            .collect()
    } else {
        sibling_ids
            .iter()
            .chain(caller_ids.iter())
            .copied()
            .filter(|client_order_id| {
                let order = cache.order(client_order_id).unwrap();
                order.instrument_id() == target_id && side_matches(order.order_side())
            })
            .collect()
    };
    expected_canceled.sort_unstable();

    let all_ids: Vec<_> = sibling_ids
        .iter()
        .chain(caller_ids.iter())
        .copied()
        .collect();
    let mut actual_canceled = Vec::new();

    for client_order_id in &all_ids {
        let order = cache.order(client_order_id).unwrap();
        let expected_strategy = if sibling_ids.contains(client_order_id) {
            StrategyId::from("CANCEL-SEEDER-001-701")
        } else {
            StrategyId::from("CANCEL-CALLER-001-702")
        };
        let should_cancel = expected_canceled.contains(client_order_id);

        assert_eq!(order.client_order_id(), *client_order_id);
        assert_eq!(order.strategy_id(), expected_strategy);
        assert_eq!(
            order.status(),
            if should_cancel {
                OrderStatus::Canceled
            } else {
                OrderStatus::Accepted
            }
        );
        assert_eq!(order.account_id(), Some(AccountId::from("BINANCE-001")));
        assert_eq!(
            cache.client_id(client_order_id).copied(),
            Some(ClientId::from("BINANCE"))
        );

        if order.is_canceled() {
            actual_canceled.push(*client_order_id);
        }
    }
    actual_canceled.sort_unstable();

    assert_eq!(actual_canceled, expected_canceled);
    assert!(
        sibling_ids.iter().any(|client_order_id| {
            cache
                .order(client_order_id)
                .is_some_and(|order| order.instrument_id() == other_id && order.is_open())
        }),
        "the other-instrument order must survive"
    );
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

fn create_engine_with_latency(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    config: BacktestEngineConfig,
) -> (BacktestEngine, InstrumentId) {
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

    (engine, instrument_id)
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

fn perpetual_with_venue(base: &CryptoPerpetual, venue: Venue) -> CryptoPerpetual {
    let mut copy = base.clone();
    copy.id = InstrumentId::new(base.raw_symbol, venue);
    copy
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

#[rstest]
fn test_add_venue_with_oto_full_trigger(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let config = BacktestEngineConfig::default();
    let mut engine = BacktestEngine::new(config).unwrap();

    let result = engine.add_venue(
        SimulatedVenueConfig::builder()
            .venue(Venue::from("BINANCE"))
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![Money::from("1_000_000 USDT")])
            .oto_full_trigger(true)
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .build()
            .unwrap(),
    );
    assert!(result.is_ok());

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();

    let quotes = vec![quote(instrument_id, "1000.00", "1000.10", 1_000_000_000)];
    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();
    assert_eq!(engine.get_result().iterations, 1);
}

#[cfg(feature = "streaming")]
#[rstest]
fn test_end_returns_streaming_write_error() {
    use nautilus_common::msgbus::{self, switchboard};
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

#[rstest]
#[case::buy_through(OrderSide::Buy, "49500.00", "49995.00", "49400.00")]
#[case::buy_touch(OrderSide::Buy, "49500.00", "49995.00", "49500.00")]
#[case::sell_through(OrderSide::Sell, "50500.00", "50005.00", "50600.00")]
#[case::sell_touch(OrderSide::Sell, "50500.00", "50005.00", "50500.00")]
fn test_trade_budget_survives_callback_settlement(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] side: OrderSide,
    #[case] entry_price: &str,
    #[case] child_price: &str,
    #[case] final_price: &str,
    #[values(0, 50_000_000)] latency: u64,
    #[values(false, true)] use_message_queue: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(instrument_id.venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USDT")])
                .bar_execution(false)
                .trade_execution(true)
                .liquidity_consumption(true)
                .use_message_queue(use_message_queue)
                .latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
                    DurationNanos::new(latency),
                    DurationNanos::default(),
                    DurationNanos::default(),
                    DurationNanos::default(),
                )))
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    engine.add_instrument(&instrument).unwrap();
    let fills = Rc::new(RefCell::new(Vec::new()));
    engine
        .add_strategy(TradeFillChain::new(
            instrument_id,
            side,
            Price::from(entry_price),
            Price::from(child_price),
            Rc::clone(&fills),
        ))
        .unwrap();
    let aggressor = if side == OrderSide::Buy {
        AggressorSide::Sell
    } else {
        AggressorSide::Buy
    };
    let opposite = if side == OrderSide::Buy {
        AggressorSide::Buy
    } else {
        AggressorSide::Sell
    };
    let first_ts = 1_000_000_000_u64;
    let data = [
        ("50000.00", "1.000", opposite),
        (entry_price, "0.010", aggressor),
        ("50000.00", "0.010", opposite),
        (final_price, "0.010", aggressor),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (price, size, aggressor))| {
        let ts = UnixNanos::from(first_ts + i as u64 * (latency + 1));
        Data::Trade(TradeTick::new(
            instrument_id,
            Price::from(price),
            Quantity::from(size),
            aggressor,
            TradeId::new(format!("T-{i}")),
            ts,
            ts,
        ))
    })
    .collect();
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let fills = fills.borrow();
    let actual: Vec<_> = fills
        .iter()
        .map(|fill| {
            (
                fill.client_order_id,
                fill.order_side,
                fill.last_qty,
                fill.last_px,
                fill.liquidity_side,
                fill.ts_event,
            )
        })
        .collect();
    let child_side = if side == OrderSide::Buy {
        OrderSide::Sell
    } else {
        OrderSide::Buy
    };
    let expected_child_price = if latency == 0 || !use_message_queue {
        child_price
    } else {
        "50000.00"
    };
    let expected_child_liquidity = if latency == 0 || !use_message_queue {
        LiquiditySide::Maker
    } else {
        LiquiditySide::Taker
    };
    assert_eq!(
        actual,
        vec![
            (
                ClientOrderId::from("O-ENTRY"),
                side,
                Quantity::from("0.010"),
                Price::from(entry_price),
                expected_child_liquidity,
                UnixNanos::from(first_ts + latency + 1)
            ),
            (
                ClientOrderId::from("O-CHAIN-1"),
                child_side,
                Quantity::from("0.010"),
                Price::from(expected_child_price),
                expected_child_liquidity,
                UnixNanos::from(first_ts + 2 * (latency + 1))
            ),
            (
                ClientOrderId::from("O-ENTRY"),
                side,
                Quantity::from("0.010"),
                Price::from(entry_price),
                LiquiditySide::Maker,
                UnixNanos::from(first_ts + 3 * (latency + 1))
            ),
        ]
    );
    let cache = engine.kernel().cache();
    let cache = cache.borrow();
    assert_eq!(
        cache
            .order(&ClientOrderId::from("O-ENTRY"))
            .unwrap()
            .leaves_qty(),
        Quantity::from("0.000")
    );
    assert_eq!(
        cache
            .order(&ClientOrderId::from("O-CHAIN-1"))
            .unwrap()
            .leaves_qty(),
        Quantity::from("0.000")
    );
    assert_eq!(
        cache
            .order(&ClientOrderId::from("O-CHAIN-2"))
            .unwrap()
            .leaves_qty(),
        Quantity::from("0.010")
    );
}

struct TradeFillChain {
    core: StrategyCore,
    instrument_id: InstrumentId,
    side: OrderSide,
    entry_price: Price,
    child_price: Price,
    submitted: bool,
    fills: Rc<RefCell<Vec<OrderFilled>>>,
}

impl TradeFillChain {
    fn new(
        instrument_id: InstrumentId,
        side: OrderSide,
        entry_price: Price,
        child_price: Price,
        fills: Rc<RefCell<Vec<OrderFilled>>>,
    ) -> Self {
        Self {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("TRADE-CHAIN-001")),
                order_id_tag: Some("001".to_string()),
                ..Default::default()
            }),
            instrument_id,
            side,
            entry_price,
            child_price,
            submitted: false,
            fills,
        }
    }

    fn submit_limit(
        &mut self,
        side: OrderSide,
        quantity: Quantity,
        price: Price,
        id: ClientOrderId,
    ) -> anyhow::Result<()> {
        let order = self
            .order()
            .limit()
            .instrument_id(self.instrument_id)
            .order_side(side)
            .quantity(quantity)
            .price(price)
            .client_order_id(id)
            .call();
        self.submit_order(order, None, None, None)
    }
}

nautilus_strategy!(TradeFillChain, {
    fn on_order_filled(&mut self, event: &OrderFilled) {
        self.fills.borrow_mut().push(event.clone());
        let side = if event.order_side == OrderSide::Buy {
            OrderSide::Sell
        } else {
            OrderSide::Buy
        };
        let price = if side == self.side {
            self.entry_price
        } else {
            self.child_price
        };
        let id = ClientOrderId::new(format!("O-CHAIN-{}", self.fills.borrow().len()));
        self.submit_limit(side, Quantity::from("0.010"), price, id)
            .unwrap();
    }
});

impl Debug for TradeFillChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(TradeFillChain)).finish()
    }
}

impl DataActor for TradeFillChain {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_trades(self.instrument_id, None, None);
        Ok(())
    }

    fn on_trade(&mut self, _tick: &TradeTick) -> anyhow::Result<()> {
        if !self.submitted {
            self.submitted = true;
            self.submit_limit(
                self.side,
                Quantity::from("0.020"),
                self.entry_price,
                ClientOrderId::from("O-ENTRY"),
            )?;
        }
        Ok(())
    }
}

#[derive(Debug)]
struct NativeMarkStop {
    core: StrategyCore,
    instrument_id: InstrumentId,
    side: OrderSide,
    trigger_type: TriggerType,
    submitted: bool,
}

nautilus_strategy!(NativeMarkStop);

impl DataActor for NativeMarkStop {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        if self.submitted {
            return Ok(());
        }

        self.submitted = true;

        let trigger = Price::from(if self.side == OrderSide::Buy {
            "1010.00"
        } else {
            "990.00"
        });

        let order = self
            .order()
            .stop_market()
            .instrument_id(self.instrument_id)
            .order_side(self.side)
            .quantity(Quantity::from("1.000"))
            .trigger_price(trigger)
            .trigger_type(self.trigger_type)
            .call();
        self.submit_order(order, None, None, None)
    }
}

#[rstest]
#[case::mark_only(true, false, false, true)]
#[case::quote_only(false, true, false, true)]
#[case::last_only(false, false, true, true)]
#[case::neither(false, false, false, true)]
#[case::missing_mark(false, true, false, false)]
fn test_native_mark_price_stop_election(
    #[case] mark_crosses: bool,
    #[case] quote_crosses: bool,
    #[case] last_crosses: bool,
    #[case] has_mark: bool,
    #[values(
        (OrderSide::Buy, "1020.00", "1001.00"),
        (OrderSide::Sell, "980.00", "999.00")
    )]
    direction: (OrderSide, &str, &str),
    #[values(false, true)] trade_execution: bool,
    #[values(TriggerType::MarkPrice, TriggerType::LastPrice)] trigger_type: TriggerType,
) {
    let (side, crossed, fill_price) = direction;
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let mut engine = native_mark_stop_engine(&instrument, side, trigger_type, trade_execution, 0);

    let (bid, ask) = if quote_crosses {
        (crossed, crossed)
    } else {
        ("999.00", "1001.00")
    };

    let mut data = vec![quote(instrument_id, "999.00", "1001.00", 1_000_000_000)];
    if has_mark {
        data.push(Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("1000.00"),
            2_000_000_000.into(),
            2_000_000_000.into(),
        )));
    }

    data.push(quote(instrument_id, bid, ask, 3_000_000_000));
    data.push(Data::Trade(TradeTick::new(
        instrument_id,
        Price::from(if last_crosses { crossed } else { "1000.00" }),
        Quantity::from("10.000"),
        AggressorSide::NoAggressor,
        TradeId::from("LAST-CONTROL"),
        4_000_000_000.into(),
        4_000_000_000.into(),
    )));
    data.push(quote(instrument_id, bid, ask, 5_000_000_000));
    if mark_crosses {
        data.push(Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from(crossed),
            6_000_000_000.into(),
            6_000_000_000.into(),
        )));
    }

    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();
    let cache = engine.kernel().cache.borrow();
    let orders = cache.orders(None, Some(&instrument_id), None, None, None);

    let [order] = orders.as_slice() else {
        panic!("expected one native stop");
    };

    let should_fill = match trigger_type {
        TriggerType::MarkPrice => mark_crosses,
        _ => last_crosses,
    };

    assert_eq!(order.trigger_type(), Some(trigger_type));
    assert_eq!(order.order_side(), side);
    assert_eq!(order.quantity(), Quantity::from("1.000"));

    let (status, filled_qty) = if should_fill {
        (OrderStatus::Filled, Quantity::from("1.000"))
    } else {
        (OrderStatus::Accepted, Quantity::from("0.000"))
    };

    assert_eq!(order.status(), status);
    assert_eq!(order.filled_qty(), filled_qty);

    if should_fill && trigger_type == TriggerType::MarkPrice {
        assert_eq!(order.avg_px(), Some(Price::from(fill_price).as_decimal()));

        let fill = order
            .events()
            .iter()
            .find_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill),
                _ => None,
            })
            .unwrap();

        assert_eq!(fill.ts_event, UnixNanos::from(6_000_000_000));
    }
}

#[rstest]
fn test_native_mark_price_tick_settles_delayed_submission(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let mut engine = native_mark_stop_engine(
        &instrument,
        OrderSide::Buy,
        TriggerType::MarkPrice,
        false,
        500_000_000,
    );
    let data = vec![
        quote(instrument_id, "999.00", "1001.00", 1_000_000_000),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("1000.00"),
            2_000_000_000.into(),
            2_000_000_000.into(),
        )),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("1020.00"),
            3_000_000_000.into(),
            3_000_000_000.into(),
        )),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();
    let cache = engine.kernel().cache.borrow();
    let orders = cache.orders(None, Some(&instrument_id), None, None, None);

    let [order] = orders.as_slice() else {
        panic!("expected one mark stop");
    };

    let accepted = order
        .events()
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Accepted(event) => Some(event),
            _ => None,
        })
        .unwrap();

    assert_eq!(accepted.ts_event, UnixNanos::from(2_000_000_000));
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), Quantity::from("1.000"));
    assert_eq!(order.avg_px(), Some(dec!(1001)));
}

fn native_mark_stop_engine(
    instrument: &InstrumentAny,
    side: OrderSide,
    trigger_type: TriggerType,
    trade_execution: bool,
    insert_latency: u64,
) -> BacktestEngine {
    let instrument_id = instrument.id();
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(instrument_id.venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("100_000 USDT")])
                .trade_execution(trade_execution)
                .latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
                    DurationNanos::default(),
                    DurationNanos::new(insert_latency),
                    DurationNanos::default(),
                    DurationNanos::default(),
                )))
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    engine.add_instrument(instrument).unwrap();
    engine
        .add_strategy(NativeMarkStop {
            core: StrategyCore::new(StrategyConfig::default()),
            instrument_id,
            side,
            trigger_type,
            submitted: false,
        })
        .unwrap();

    engine
}

const STOP_LIMIT_TRIGGER_BASE: u64 = 1_735_689_600_000_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
struct StopLimitOrderSnapshot {
    status: OrderStatus,
    is_triggered: Option<bool>,
    ts_triggered_offset: Option<u64>,
    filled_qty: Quantity,
    leaves_qty: Quantity,
}

impl StopLimitOrderSnapshot {
    fn from_order(order: &OrderAny) -> Self {
        let ts_triggered = match order {
            OrderAny::StopLimit(stop_limit) => stop_limit.ts_triggered,
            OrderAny::LimitIfTouched(lit) => lit.ts_triggered,
            OrderAny::TrailingStopLimit(tsl) => tsl.ts_triggered,
            _ => None,
        };

        Self {
            status: order.status(),
            is_triggered: order.is_triggered(),
            ts_triggered_offset: ts_triggered.map(|ts| ts.as_u64() - STOP_LIMIT_TRIGGER_BASE),
            filled_qty: order.filled_qty(),
            leaves_qty: order.leaves_qty(),
        }
    }
}

#[derive(Default)]
struct StopLimitTriggerProbeRecords {
    client_order_id: Option<ClientOrderId>,
    states: IndexMap<u64, StopLimitOrderSnapshot>,
    generic: Vec<(OrderEventType, u64)>,
    direct: Vec<(OrderEventType, u64)>,
}

struct StopLimitTriggerProbe {
    core: StrategyCore,
    instrument_id: InstrumentId,
    cancel: bool,
    records: Rc<RefCell<StopLimitTriggerProbeRecords>>,
}

impl StopLimitTriggerProbe {
    fn new(
        instrument_id: InstrumentId,
        cancel: bool,
        records: Rc<RefCell<StopLimitTriggerProbeRecords>>,
    ) -> Self {
        Self {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("STOP-LIMIT-PROBE-001")),
                order_id_tag: Some("001".to_string()),
                ..Default::default()
            }),
            instrument_id,
            cancel,
            records,
        }
    }
}

nautilus_strategy!(StopLimitTriggerProbe, {
    fn on_order_triggered(&mut self, event: OrderTriggered) {
        self.records.borrow_mut().direct.push((
            OrderEventType::Triggered,
            event.ts_event.as_u64() - STOP_LIMIT_TRIGGER_BASE,
        ));
    }

    fn on_order_event(&mut self, event: OrderEventAny) {
        let offset = event.ts_event().as_u64() - STOP_LIMIT_TRIGGER_BASE;
        self.records
            .borrow_mut()
            .generic
            .push((event.event_type(), offset));

        if matches!(event, OrderEventAny::Filled(_)) {
            let now_offset = self.clock().timestamp_ns().as_u64() - STOP_LIMIT_TRIGGER_BASE;
            let key = self.records.borrow().client_order_id.unwrap();
            let snapshot = {
                let cache = self.cache_rc();
                let cache = cache.borrow();
                StopLimitOrderSnapshot::from_order(&cache.order(&key).unwrap())
            };
            self.records
                .borrow_mut()
                .states
                .insert(now_offset, snapshot);
        }
    }
});

impl Debug for StopLimitTriggerProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(StopLimitTriggerProbe)).finish()
    }
}

impl DataActor for StopLimitTriggerProbe {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);

        for t in [10_u64, 14, 26, 27, 29, 30, 31] {
            self.clock().set_time_alert_ns(
                &t.to_string(),
                UnixNanos::from(STOP_LIMIT_TRIGGER_BASE + t),
                None,
                None,
            )?;
        }

        Ok(())
    }

    fn on_time_event(&mut self, _event: &TimeEvent) -> anyhow::Result<()> {
        let t = self.clock().timestamp_ns().as_u64() - STOP_LIMIT_TRIGGER_BASE;
        if t == 10 {
            let order = self
                .order()
                .stop_limit()
                .instrument_id(self.instrument_id)
                .order_side(OrderSide::Sell)
                .quantity(Quantity::from("3"))
                .price(Price::from("96"))
                .trigger_price(Price::from("98"))
                .trigger_type(TriggerType::BidAsk)
                .call();
            self.records.borrow_mut().client_order_id = Some(order.client_order_id());
            self.submit_order(order, None, None, None)?;
        } else if t == 26 && self.cancel {
            let key = self.records.borrow().client_order_id.unwrap();
            self.cancel_order(key, None, None)?;
        } else if matches!(t, 27 | 29 | 31) {
            let key = self.records.borrow().client_order_id.unwrap();

            let snapshot = {
                let cache = self.cache_rc();
                let cache = cache.borrow();
                StopLimitOrderSnapshot::from_order(&cache.order(&key).unwrap())
            };

            self.records.borrow_mut().states.insert(t, snapshot);
        }

        Ok(())
    }
}

fn run_stop_limit_trigger_case(bid: u64, size: u64, cancel: bool, logging: Option<LoggerConfig>) {
    let base = UnixNanos::from(STOP_LIMIT_TRIGGER_BASE);
    let instrument_id = InstrumentId::from("WIDGET.SIM");
    let usd = Currency::USD();
    let instrument = InstrumentAny::Equity(
        Equity::builder()
            .instrument_id(instrument_id)
            .raw_symbol(Symbol::from("WIDGET"))
            .currency(usd)
            .price_precision(0)
            .price_increment(Price::from("1"))
            .ts_event(base)
            .ts_init(base)
            .build()
            .unwrap(),
    );

    let config = match logging {
        Some(logging) => BacktestEngineConfig::builder()
            .run_analysis(false)
            .logging(logging)
            .build(),
        None => BacktestEngineConfig::builder().run_analysis(false).build(),
    };

    let mut engine = BacktestEngine::new(config).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(Venue::from("SIM"))
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1000 USD")])
                .base_currency(usd)
                .fee_model(
                    FeeModelAny::Fixed(FixedFeeModel::new(Money::from("0 USD"), None).unwrap())
                        .into(),
                )
                .use_message_queue(true)
                .liquidity_consumption(true)
                .latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
                    DurationNanos::new(4),
                    DurationNanos::default(),
                    DurationNanos::default(),
                    DurationNanos::default(),
                )))
                .build()
                .unwrap(),
        )
        .unwrap();
    engine.add_instrument(&instrument).unwrap();

    let records = Rc::new(RefCell::new(StopLimitTriggerProbeRecords::default()));
    engine
        .add_strategy(StopLimitTriggerProbe::new(
            instrument_id,
            cancel,
            Rc::clone(&records),
        ))
        .unwrap();

    let quotes = [(1_u64, 100_u64, 3_u64), (28, bid, size), (40, 98, 3)]
        .into_iter()
        .map(|(t, p, n)| {
            let ts = UnixNanos::from(STOP_LIMIT_TRIGGER_BASE + t);
            Data::Quote(QuoteTick::new(
                instrument_id,
                Price::from(p.to_string().as_str()),
                Price::from("101"),
                Quantity::from(n.to_string().as_str()),
                Quantity::from("3"),
                ts,
                ts,
            ))
        })
        .collect();

    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let (history, final_snapshot) = {
        let cache = engine.kernel().cache.borrow();
        let key = records.borrow().client_order_id.unwrap();
        let order = cache.order(&key).unwrap();

        let history: Vec<(OrderEventType, u64)> = order
            .events()
            .into_iter()
            .map(|e| {
                (
                    e.event_type(),
                    e.ts_event().as_u64() - STOP_LIMIT_TRIGGER_BASE,
                )
            })
            .collect();

        (history, StopLimitOrderSnapshot::from_order(&order))
    };

    engine.dispose();

    let records = records.borrow();

    let immediate = if bid >= 96 { size } else { 0 };
    let canceled = cancel && immediate < 3;

    assert!(history.contains(&(OrderEventType::Accepted, 14)));
    let pending_cancels: Vec<u64> = history
        .iter()
        .filter_map(|(kind, t)| (*kind == OrderEventType::PendingCancel).then_some(*t))
        .collect();
    assert_eq!(pending_cancels, if cancel { vec![26] } else { Vec::new() });
    assert_eq!(
        records.states[&27].status,
        if cancel {
            OrderStatus::PendingCancel
        } else {
            OrderStatus::Accepted
        }
    );
    assert_eq!(records.states[&29].is_triggered, Some(true));
    assert_eq!(records.states[&29].ts_triggered_offset, Some(28));
    assert_eq!(
        records.states[&29].filled_qty,
        Quantity::from(immediate.to_string().as_str())
    );
    assert_eq!(
        records.states[&29].leaves_qty,
        Quantity::from((3 - immediate).to_string().as_str())
    );

    let cancels: Vec<u64> = history
        .iter()
        .filter_map(|(kind, t)| (*kind == OrderEventType::Canceled).then_some(*t))
        .collect();
    assert_eq!(cancels, if canceled { vec![30] } else { Vec::new() });

    let expected_final_filled = if canceled { immediate } else { 3 };
    assert_eq!(
        final_snapshot.status,
        if canceled {
            OrderStatus::Canceled
        } else {
            OrderStatus::Filled
        }
    );
    assert_eq!(
        final_snapshot.filled_qty,
        Quantity::from(expected_final_filled.to_string().as_str())
    );
    assert_eq!(
        final_snapshot.leaves_qty,
        Quantity::from((3 - expected_final_filled).to_string().as_str())
    );
    assert_eq!(final_snapshot.is_triggered, Some(true));
    assert_eq!(final_snapshot.ts_triggered_offset, Some(28));

    let triggers: Vec<u64> = history
        .iter()
        .filter_map(|(kind, t)| (*kind == OrderEventType::Triggered).then_some(*t))
        .collect();
    assert_eq!(triggers, vec![28]);

    if expected_final_filled > 0 {
        let filled_at = if immediate > 0 { 28 } else { 40 };
        assert_eq!(records.states[&filled_at].is_triggered, Some(true));
        assert_eq!(records.states[&filled_at].ts_triggered_offset, Some(28));

        let trigger_pos = history
            .iter()
            .position(|entry| *entry == (OrderEventType::Triggered, 28))
            .unwrap();
        let first_fill_pos = history
            .iter()
            .position(|entry| *entry == (OrderEventType::Filled, filled_at))
            .unwrap();
        assert!(trigger_pos < first_fill_pos);
    }

    assert_eq!(records.direct, vec![(OrderEventType::Triggered, 28)]);
    let generic_triggers: Vec<u64> = records
        .generic
        .iter()
        .filter_map(|(kind, t)| (*kind == OrderEventType::Triggered).then_some(*t))
        .collect();
    assert_eq!(generic_triggers, vec![28]);
}

// Regression for issue #6053 across full, partial, and no immediate fill with and without cancel
#[rstest]
#[case::full_fill_no_cancel(97, 3, false)]
#[case::full_fill_with_cancel(97, 3, true)]
#[case::partial_fill_no_cancel(97, 1, false)]
#[case::partial_fill_with_cancel(97, 1, true)]
#[case::unfilled_no_cancel(95, 3, false)]
#[case::unfilled_with_cancel(95, 3, true)]
fn test_stop_limit_trigger_and_pending_cancel_combinations(
    #[case] bid: u64,
    #[case] size: u64,
    #[case] cancel: bool,
) {
    run_stop_limit_trigger_case(bid, size, cancel, None);
}

#[rstest]
fn test_stop_limit_trigger_emits_no_invalid_state_transition_warning() {
    const CHILD: &str = "NAUTILUS_TEST_STOP_LIMIT_TRIGGER_LOG_CHILD";
    const WARNING_PROBE: &str = "stop_limit_trigger_warning_probe";

    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "backtest_engine::test_stop_limit_trigger_emits_no_invalid_state_transition_warning",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    let directory = TempDir::new().unwrap();
    let log_path = directory.path().join("stop-limit-trigger.log");

    let logging = LoggerConfig {
        stdout_level: LevelFilter::Off,
        fileout_level: LevelFilter::Warn,
        file_config: Some(FileWriterConfig {
            directory: Some(directory.path().to_str().unwrap().to_string()),
            file_name: Some("stop-limit-trigger".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };

    for (bid, size) in [(97_u64, 3_u64), (97, 1), (95, 3)] {
        for cancel in [false, true] {
            run_stop_limit_trigger_case(bid, size, cancel, Some(logging.clone()));
        }
    }

    log::warn!("{WARNING_PROBE}");
    logging_shutdown();
    let log_contents =
        std::fs::read_to_string(&log_path).expect("Expected backtest warning log file to exist");
    assert!(
        log_contents.contains(WARNING_PROBE),
        "Expected warning capture probe in backtest log:\n{log_contents}"
    );
    assert!(
        !log_contents.contains("InvalidStateTrigger"),
        "Unexpected invalid transition warning in backtest log:\n{log_contents}"
    );
}

struct SyncLimitStyleTriggerStrategy {
    core: StrategyCore,
    instrument_id: InstrumentId,
    order_type: OrderType,
    submitted: bool,
    client_order_id: Rc<RefCell<Option<ClientOrderId>>>,
    direct_triggers: Rc<RefCell<Vec<UnixNanos>>>,
    generic_triggers: Rc<RefCell<Vec<UnixNanos>>>,
}

nautilus_strategy!(SyncLimitStyleTriggerStrategy, {
    fn on_order_triggered(&mut self, event: OrderTriggered) {
        self.direct_triggers.borrow_mut().push(event.ts_event);
    }

    fn on_order_event(&mut self, event: OrderEventAny) {
        if let OrderEventAny::Triggered(triggered) = event {
            self.generic_triggers.borrow_mut().push(triggered.ts_event);
        }
    }
});

impl Debug for SyncLimitStyleTriggerStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(SyncLimitStyleTriggerStrategy))
            .finish()
    }
}

impl DataActor for SyncLimitStyleTriggerStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        if self.submitted {
            return Ok(());
        }

        self.submitted = true;

        let order = match self.order_type {
            OrderType::StopLimit => self
                .order()
                .stop_limit()
                .instrument_id(self.instrument_id)
                .order_side(OrderSide::Sell)
                .quantity(Quantity::from("1.000"))
                .price(Price::from("96.00"))
                .trigger_price(Price::from("98.00"))
                .trigger_type(TriggerType::BidAsk)
                .call(),
            OrderType::LimitIfTouched => self
                .order()
                .limit_if_touched()
                .instrument_id(self.instrument_id)
                .order_side(OrderSide::Sell)
                .quantity(Quantity::from("1.000"))
                .price(Price::from("102.00"))
                .trigger_price(Price::from("102.00"))
                .trigger_type(TriggerType::MarkPrice)
                .call(),
            OrderType::TrailingStopLimit => self
                .order()
                .trailing_stop_limit()
                .instrument_id(self.instrument_id)
                .order_side(OrderSide::Sell)
                .quantity(Quantity::from("1.000"))
                .trailing_offset(dec!(2))
                .limit_offset(dec!(4))
                .trailing_offset_type(TrailingOffsetType::Price)
                .trigger_type(TriggerType::BidAsk)
                .call(),
            _ => unreachable!(),
        };

        *self.client_order_id.borrow_mut() = Some(order.client_order_id());
        self.submit_order(order, None, None, None)
    }
}

#[rstest]
#[case::stop_limit(OrderType::StopLimit, false)]
#[case::stop_limit_immediate(OrderType::StopLimit, true)]
#[case::limit_if_touched(OrderType::LimitIfTouched, false)]
#[case::limit_if_touched_immediate(OrderType::LimitIfTouched, true)]
#[case::trailing_stop_limit(OrderType::TrailingStopLimit, false)]
fn test_synchronous_backtest_limit_style_trigger_delivers_callbacks_once(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] order_type: OrderType,
    #[case] immediate_trigger_on_submit: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    let mut engine =
        BacktestEngine::new(BacktestEngineConfig::builder().run_analysis(false).build()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(instrument_id.venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("100_000 USDT")])
                .use_message_queue(false)
                .reject_stop_orders(false)
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    engine.add_instrument(&instrument).unwrap();

    let client_order_id = Rc::new(RefCell::new(None));
    let direct_triggers = Rc::new(RefCell::new(Vec::new()));
    let generic_triggers = Rc::new(RefCell::new(Vec::new()));
    engine
        .add_strategy(SyncLimitStyleTriggerStrategy {
            core: StrategyCore::new(StrategyConfig::default()),
            instrument_id,
            order_type,
            submitted: false,
            client_order_id: Rc::clone(&client_order_id),
            direct_triggers: Rc::clone(&direct_triggers),
            generic_triggers: Rc::clone(&generic_triggers),
        })
        .unwrap();

    let mark = |price: &str, ts: u64| {
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from(price),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        ))
    };

    let data = match (order_type, immediate_trigger_on_submit) {
        (OrderType::LimitIfTouched, false) => vec![
            quote(instrument_id, "100.00", "101.00", 1_000_000_000),
            mark("102.00", 2_000_000_000),
            mark("102.00", 3_000_000_000),
            quote(instrument_id, "103.00", "105.00", 4_000_000_000),
        ],
        (OrderType::LimitIfTouched, true) => vec![
            mark("102.00", 500_000_000),
            quote(instrument_id, "100.00", "101.00", 1_000_000_000),
            mark("102.00", 2_000_000_000),
            quote(instrument_id, "103.00", "105.00", 3_000_000_000),
        ],
        (OrderType::TrailingStopLimit, false) => vec![
            quote(instrument_id, "100.00", "101.00", 1_000_000_000),
            quote(instrument_id, "100.00", "101.00", 1_500_000_000),
            quote(instrument_id, "95.00", "101.00", 2_000_000_000),
            quote(instrument_id, "95.00", "101.00", 3_000_000_000),
            quote(instrument_id, "97.00", "101.00", 4_000_000_000),
        ],
        (_, false) => vec![
            quote(instrument_id, "100.00", "101.00", 1_000_000_000),
            quote(instrument_id, "95.00", "101.00", 2_000_000_000),
            quote(instrument_id, "95.00", "101.00", 3_000_000_000),
            quote(instrument_id, "97.00", "101.00", 4_000_000_000),
        ],
        (_, true) => vec![
            quote(instrument_id, "95.00", "101.00", 1_000_000_000),
            quote(instrument_id, "95.00", "101.00", 2_000_000_000),
            quote(instrument_id, "97.00", "101.00", 3_000_000_000),
        ],
    };

    let expected_trigger_ts = if immediate_trigger_on_submit {
        UnixNanos::from(1_000_000_000)
    } else {
        UnixNanos::from(2_000_000_000)
    };

    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let key = client_order_id.borrow().unwrap();

    {
        let cache = engine.kernel().cache.borrow();
        let order = cache.order(&key).unwrap();
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.is_triggered(), Some(true));

        let trigger_events: Vec<UnixNanos> = order
            .events()
            .into_iter()
            .filter_map(|e| match e {
                OrderEventAny::Triggered(t) => Some(t.ts_event),
                _ => None,
            })
            .collect();

        assert_eq!(trigger_events, vec![expected_trigger_ts]);
    }

    engine.dispose();

    assert_eq!(*direct_triggers.borrow(), vec![expected_trigger_ts]);
    assert_eq!(*generic_triggers.borrow(), vec![expected_trigger_ts]);
}
