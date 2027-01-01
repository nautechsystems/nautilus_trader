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
    rc::Rc,
};

use indexmap::IndexMap;
use nautilus_backtest::{
    config::BacktestEngineConfig, engine::BacktestEngine, modules::SimulationModuleHandle,
};
use nautilus_common::{
    actor::{
        self, CallbackDispatchError, DataActor, DataActorCore, DataActorNative, callback_failure,
        callbacks_queued,
        data_actor::DataActorConfig,
        registry::{ActorAccessError, ActorEntry, register_actor, try_get_actor_unchecked},
    },
    component::Component,
    enums::ComponentState,
    messages::system::ComponentStateChanged,
    msgbus::{self, MessagingSwitchboard},
    nautilus_actor,
    signal::Signal,
    timer::{TimeEvent, TimeEventCallback},
};
use nautilus_core::UnixNanos;
use nautilus_data::engine::DataEngine;
use nautilus_execution::{
    engine::stubs::StubExecutionClient,
    models::fee::{FeeModelAny, MakerTakerFeeModel},
};
use nautilus_model::{
    data::{QuoteTick, stubs::stub_custom_data},
    enums::{BookType, OrderSide, OrderStatus, TimeInForce},
    identifiers::{AccountId, ActorId, ClientId, ClientOrderId, InstrumentId, StrategyId},
    instruments::{CryptoPerpetual, Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    orders::Order,
    types::{Price, Quantity},
};
use nautilus_testkit::{
    cache::TestCacheDatabaseControl,
    components::{StateActor, StateStrategy},
};
use nautilus_trading::Strategy;
use rstest::rstest;
use ustr::Ustr;

use super::*;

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

#[rstest]
fn test_end_drains_diagnostics_callbacks() {
    let trace = Rc::new(RefCell::new(Vec::new()));
    register_actor(TurnActor);

    let module = TestSimulationModule {
        callback_trace: trace.clone(),
        ..Default::default()
    };

    let mut engine = create_engine_with_modules(
        BacktestEngineConfig::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        vec![SimulationModuleHandle::new(module)],
    );
    engine
        .run(Some(0.into()), Some(1.into()), None, true)
        .unwrap();
    trace.borrow_mut().clear();
    engine.end().unwrap();

    assert_eq!(*trace.borrow(), ["published", "delivered"]);
}

#[rstest]
fn test_backtest_state_persistence_loads_before_start_and_saves_after_settle() {
    let actor_id = ActorId::from("BACKTEST-STATE-ACTOR");
    let strategy_id = StrategyId::from("BACKTEST-STATE-STRATEGY-001");
    let actor_load = IndexMap::from([("actor-load".to_string(), b"actor-loaded".to_vec())]);
    let strategy_load =
        IndexMap::from([("strategy-load".to_string(), b"strategy-loaded".to_vec())]);
    let actor_save = IndexMap::from([("actor-save".to_string(), b"actor-saved".to_vec())]);
    let strategy_save = IndexMap::from([("strategy-save".to_string(), b"strategy-saved".to_vec())]);
    let (database, control) = TestCacheDatabaseControl::create();
    control.set_actor_state(actor_id, &actor_load);
    control.set_strategy_state(strategy_id, &strategy_load);

    let config = BacktestEngineConfig {
        load_state: true,
        save_state: true,
        run_analysis: false,
        ..Default::default()
    };

    let mut engine = BacktestEngine::new(config).unwrap();
    engine
        .kernel()
        .cache
        .borrow_mut()
        .set_database(Box::new(database));
    engine
        .add_actor(StateActor::new(
            actor_id,
            control.clone(),
            actor_save.clone(),
        ))
        .unwrap();
    engine
        .add_strategy(StateStrategy::new(
            strategy_id,
            control.clone(),
            strategy_save.clone(),
        ))
        .unwrap();

    engine
        .run(
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(1)),
            None,
            false,
        )
        .unwrap();
    engine.dispose();

    assert_eq!(
        control.events(),
        vec![
            "actor.load:BACKTEST-STATE-ACTOR",
            "actor.on_load",
            "strategy.load:BACKTEST-STATE-STRATEGY-001",
            "strategy.on_load",
            "actor.on_start",
            "strategy.on_start",
            "strategy.on_stop",
            "actor.on_stop",
            "actor.on_save",
            "actor.update:BACKTEST-STATE-ACTOR",
            "strategy.on_save",
            "strategy.update:BACKTEST-STATE-STRATEGY-001",
            "database.close",
        ]
    );
    assert_eq!(control.actor_state(&actor_id), Some(actor_save));
    assert_eq!(control.strategy_state(&strategy_id), Some(strategy_save));
    assert_eq!(engine.backtest_end(), Some(UnixNanos::from(0)));
}

#[rstest]
fn test_backtest_state_persistence_reports_callback_errors_after_shutdown() {
    let actor_id = ActorId::from("BACKTEST-FAIL-SAVE-ACTOR");
    let strategy_id = StrategyId::from("BACKTEST-FAIL-SAVE-STRATEGY-001");
    let (database, control) = TestCacheDatabaseControl::create();

    let config = BacktestEngineConfig {
        save_state: true,
        run_analysis: false,
        ..Default::default()
    };

    let mut engine = BacktestEngine::new(config).unwrap();
    engine
        .kernel()
        .cache
        .borrow_mut()
        .set_database(Box::new(database));
    engine
        .add_actor(StateActor::new(actor_id, control.clone(), IndexMap::new()).with_fail_save())
        .unwrap();
    engine
        .add_strategy(
            StateStrategy::new(strategy_id, control.clone(), IndexMap::new()).with_fail_save(),
        )
        .unwrap();

    let error = engine
        .run(
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(1)),
            None,
            false,
        )
        .unwrap_err();
    engine.dispose();

    assert_eq!(
        error.to_string(),
        "Failed to save component state: actor BACKTEST-FAIL-SAVE-ACTOR callback: test actor \
         on_save failure; strategy BACKTEST-FAIL-SAVE-STRATEGY-001 callback: test strategy \
         on_save failure"
    );
    assert_eq!(
        control.events(),
        vec![
            "actor.on_start",
            "strategy.on_start",
            "strategy.on_stop",
            "actor.on_stop",
            "actor.on_save",
            "strategy.on_save",
            "database.close",
        ]
    );
    assert!(!engine.kernel().trader.borrow().is_running());
    assert_eq!(engine.backtest_end(), Some(UnixNanos::from(0)));
}

fn create_binance_engine(modules: Vec<SimulationModuleHandle>) -> BacktestEngine {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .modules(modules)
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();
    engine
}

#[rstest]
fn test_end_post_stop_callback_error_stops_clients_once() {
    #[derive(Debug)]
    struct DiagnosticsCallbackFailureModule;

    impl SimulationModule for DiagnosticsCallbackFailureModule {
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
            latch_publication_failure();
            Ok(())
        }

        fn reset(&self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    let mut engine = create_binance_engine(vec![SimulationModuleHandle::new(
        DiagnosticsCallbackFailureModule,
    )]);

    let stub = StubExecutionClient::new(
        ClientId::from("STOP-COUNT"),
        AccountId::from("STOP-COUNT-001"),
        Venue::from("STOP-COUNT"),
        OmsType::Netting,
        None,
    );

    engine
        .kernel()
        .exec_engine
        .borrow_mut()
        .register_client(Box::new(stub.clone()))
        .unwrap();
    engine
        .run(Some(UnixNanos::new(1)), Some(UnixNanos::new(2)), None, true)
        .unwrap();

    let error = engine.end().unwrap_err();
    assert_eq!(
        error.downcast_ref::<CallbackDispatchError>(),
        Some(&CallbackDispatchError::PublicationUnwound)
    );
    assert_eq!(actor::callback_failure(), None);
    assert!(engine.kernel().trader.borrow().is_stopped());
    assert_eq!(stub.stop_count(), 1);

    let retry_error = engine.end().unwrap_err();
    assert_eq!(
        retry_error.downcast_ref::<CallbackDispatchError>(),
        Some(&CallbackDispatchError::PublicationUnwound)
    );
    assert_eq!(actor::callback_failure(), None);
    assert_eq!(stub.stop_count(), 1);
}

#[rstest]
fn test_clear_components_release_trader_borrow_for_state_subscribers() {
    use nautilus_common::msgbus::ShareableMessageHandler;
    use nautilus_model::identifiers::ExecAlgorithmId;
    use nautilus_trading::{
        algorithm::{ExecutionAlgorithmConfig, ExecutionAlgorithmCore},
        nautilus_execution_algorithm,
    };
    use ustr::Ustr;

    #[derive(Debug)]
    struct NoopActor {
        core: DataActorCore,
    }

    nautilus_actor!(NoopActor);

    impl DataActor for NoopActor {}

    #[derive(Debug)]
    struct NoopStrategy {
        core: StrategyCore,
    }

    nautilus_strategy!(NoopStrategy);

    impl DataActor for NoopStrategy {}

    #[derive(Debug)]
    struct NoopAlgorithm {
        core: ExecutionAlgorithmCore,
    }

    nautilus_execution_algorithm!(NoopAlgorithm, {
        fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
            Ok(())
        }
    });

    impl DataActor for NoopAlgorithm {}

    let mut engine = create_binance_engine(Vec::new());
    let actor_id = ActorId::from("ClearActor-001");
    let strategy_id = StrategyId::from("ClearStrat-001");
    let algorithm_id = ExecAlgorithmId::from("ClearAlgo");

    let observed = Rc::new(RefCell::new(Vec::<(Ustr, ComponentState)>::new()));
    let observed_sink = observed.clone();
    let trader_reader = engine.kernel().trader.clone();
    msgbus::subscribe_any(
        MessagingSwitchboard::component_state_changed_pattern(None),
        ShareableMessageHandler::from_typed(move |event: &ComponentStateChanged| {
            let _trader_state = trader_reader.borrow().state();
            observed_sink
                .borrow_mut()
                .push((event.component_id, event.state));
        }),
        None,
    );

    engine
        .add_actor(NoopActor {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            }),
        })
        .unwrap();

    engine
        .add_strategy(NoopStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }),
        })
        .unwrap();

    engine
        .add_exec_algorithm(NoopAlgorithm {
            core: ExecutionAlgorithmCore::new(ExecutionAlgorithmConfig {
                exec_algorithm_id: Some(algorithm_id),
                ..Default::default()
            }),
        })
        .unwrap();

    engine.clear_actors().unwrap();
    engine.clear_strategies().unwrap();
    engine.clear_exec_algorithms().unwrap();

    let events = observed.borrow();
    assert!(events.contains(&(actor_id.inner(), ComponentState::Ready)));
    assert!(events.contains(&(actor_id.inner(), ComponentState::Disposing)));
    assert!(events.contains(&(actor_id.inner(), ComponentState::Disposed)));
    assert!(events.contains(&(strategy_id.inner(), ComponentState::Ready)));
    assert!(events.contains(&(strategy_id.inner(), ComponentState::Disposing)));
    assert!(events.contains(&(strategy_id.inner(), ComponentState::Disposed)));
    assert!(events.contains(&(algorithm_id.inner(), ComponentState::Ready)));
    assert!(events.contains(&(algorithm_id.inner(), ComponentState::Disposing)));
    assert!(events.contains(&(algorithm_id.inner(), ComponentState::Disposed)));
}

#[rstest]
fn test_backtest_run_stops_children_when_queued_startup_observer_faults_trader() {
    use nautilus_common::{
        actor::{DataActor, DataActorCore, data_actor::DataActorConfig},
        component::component_state,
        messages::system::ComponentStateChanged,
        nautilus_actor,
    };
    use nautilus_model::identifiers::{ActorId, ComponentId};
    use nautilus_system::trader::Trader;

    #[derive(Debug)]
    struct FaultingStartupObserver {
        core: DataActorCore,
        trader: Rc<RefCell<Trader>>,
        trader_component_id: ComponentId,
    }

    nautilus_actor!(FaultingStartupObserver);

    impl DataActor for FaultingStartupObserver {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.subscribe_component_state(Some(self.trader_component_id), None);
            Ok(())
        }

        fn on_component_state(&mut self, event: &ComponentStateChanged) -> anyhow::Result<()> {
            if event.state == ComponentState::Running {
                self.trader.borrow_mut().fault()?;
            }

            Ok(())
        }
    }

    #[derive(Debug)]
    struct ChildActor {
        core: DataActorCore,
    }

    nautilus_actor!(ChildActor);

    impl DataActor for ChildActor {}

    let mut engine = create_binance_engine(Vec::new());
    let observer_id = ActorId::from("QueuedFaultObserver-001");
    let child_id = ActorId::from("QueuedFaultChild-001");
    let trader = engine.kernel().trader.clone();
    let trader_component_id = trader.borrow().component_id();

    engine
        .add_actor(FaultingStartupObserver {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(observer_id),
                ..Default::default()
            }),
            trader: trader.clone(),
            trader_component_id,
        })
        .unwrap();

    engine
        .add_actor(ChildActor {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(child_id),
                ..Default::default()
            }),
        })
        .unwrap();

    let err = engine.run(None, None, None, false).unwrap_err();
    assert!(err.to_string().contains("RUNNING"), "{err:#}");
    assert_eq!(trader.borrow().state(), ComponentState::Faulted);
    assert_eq!(
        component_state(&observer_id.inner()).unwrap(),
        ComponentState::Stopped
    );
    assert_eq!(
        component_state(&child_id.inner()).unwrap(),
        ComponentState::Stopped
    );
}
