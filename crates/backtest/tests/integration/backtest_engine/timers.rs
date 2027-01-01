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
    rc::Rc,
    sync::atomic::{AtomicU32, Ordering},
};

use nautilus_backtest::modules::{
    AccountAdjustmentOutcome, ExchangeContext, SimulationModule, SimulationModuleHandle,
    SimulationModuleResult,
};
use nautilus_common::{
    actor::{DataActor, DataActorCore, data_actor::DataActorConfig},
    nautilus_actor,
    timer::{TimeEvent, TimeEventCallback},
};
use nautilus_core::{DurationNanos, Params, UnixNanos};
use nautilus_data::engine::config::DataEngineConfig;
use nautilus_model::{
    data::{Bar, BarSpecification, BarType, Data, QuoteTick},
    enums::{
        AggregationSource, BarAggregation, BarIntervalType, OrderSide, OrderStatus, PriceType,
    },
    identifiers::{ActorId, InstrumentId, StrategyId},
    instruments::{
        CryptoPerpetual, Instrument, InstrumentAny,
        stubs::{crypto_perpetual_ethusdt, futures_contract_es},
    },
    orders::Order,
    types::{Price, Quantity},
};
use nautilus_system::{Controller, trader::Trader};
use nautilus_trading::{Strategy, StrategyConfig, StrategyCore, nautilus_strategy};
use rstest::rstest;
use rust_decimal_macros::dec;

use super::*;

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

struct ContinuousFutureSubscriber {
    core: DataActorCore,
    bar_type: BarType,
    params: Params,
    received: Rc<RefCell<Vec<Bar>>>,
    subscribe_on_quote: Option<InstrumentId>,
    timer_name: String,
    timer_ns: UnixNanos,
    bars_at_timer: Rc<Cell<Option<usize>>>,
}

nautilus_actor!(ContinuousFutureSubscriber);

impl Debug for ContinuousFutureSubscriber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(ContinuousFutureSubscriber))
            .finish()
    }
}

impl DataActor for ContinuousFutureSubscriber {
    fn on_start(&mut self) -> anyhow::Result<()> {
        if let Some(id) = self.subscribe_on_quote {
            self.subscribe_quotes(id, None, None);
        } else {
            self.subscribe_bars(self.bar_type, None, Some(self.params.clone()));
        }
        self.clock()
            .set_time_alert_ns(&self.timer_name, self.timer_ns, None, None)?;
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        self.subscribe_bars(self.bar_type, None, Some(self.params.clone()));
        Ok(())
    }

    fn on_time_event(&mut self, _event: &TimeEvent) -> anyhow::Result<()> {
        self.bars_at_timer.set(Some(self.received.borrow().len()));
        Ok(())
    }

    fn on_bar(&mut self, bar: &Bar) -> anyhow::Result<()> {
        self.received.borrow_mut().push(*bar);
        Ok(())
    }
}

const ES_ROLL_NS: u64 = 2_000_000_000;

fn continuous_future_replay(
    interval: BarIntervalType,
    queued: bool,
) -> (BacktestEngine, Params, [InstrumentId; 3]) {
    let config = BacktestEngineConfig {
        data_engine: Some(DataEngineConfig {
            time_bars_interval_type: interval,
            time_bars_build_with_no_updates: false,
            time_bars_timestamp_on_close: true,
            ..DataEngineConfig::default()
        }),
        ..BacktestEngineConfig::default()
    };

    let mut engine = BacktestEngine::new(config).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(Venue::from("GLBX"))
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .use_message_queue(queued)
                .latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
                    DurationNanos::default(),
                    DurationNanos::new(u64::from(queued)),
                    DurationNanos::default(),
                    DurationNanos::default(),
                )))
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    let pre_id = InstrumentId::from("ESH24.GLBX");
    let post_id = InstrumentId::from("ESM24.GLBX");
    let order_instrument_id = InstrumentId::from("ESU24.GLBX");
    for instrument_id in [pre_id, post_id, order_instrument_id] {
        let mut future = futures_contract_es(Some(0.into()), Some(10_000_000_000.into()));
        future.id = instrument_id;
        future.raw_symbol = instrument_id.symbol;
        engine
            .add_instrument(&InstrumentAny::FuturesContract(future))
            .unwrap();
    }

    let params = serde_json::from_value(serde_json::json!({
        "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
        "continuous_future_transitions": [{
            "transition_time_ns": ES_ROLL_NS,
            "pre_instrument_id": pre_id.to_string(),
            "post_instrument_id": post_id.to_string(),
            "pre_price": "100.00",
            "post_price": "105.00"
        }]
    }))
    .unwrap();
    (engine, params, [pre_id, post_id, order_instrument_id])
}

#[rstest]
fn test_continuous_future_startup_order(#[values(false, true)] empty_first_batch: bool) {
    let (mut engine, params, [_, post_id, order_instrument_id]) =
        continuous_future_replay(BarIntervalType::LeftOpen, false);
    let received = Rc::new(RefCell::new(Vec::new()));
    let bar_type = BarType::from("ES.GLBX-1-TICK-LAST-INTERNAL");
    let transition_ns = ES_ROLL_NS;
    engine
        .add_actor(ContinuousFutureSubscriber {
            core: DataActorCore::new(DataActorConfig::default()),
            bar_type,
            params,
            received: Rc::clone(&received),
            subscribe_on_quote: None,
            timer_name: "after-roll".into(),
            timer_ns: UnixNanos::from(transition_ns + 2),
            bars_at_timer: Rc::default(),
        })
        .unwrap();

    let mut strategy = BarSubscriberStrategy::new(
        order_instrument_id,
        BarType::from("ESU24.GLBX-1-TICK-BID-INTERNAL"),
    );
    strategy.startup_quantity = Some(Quantity::from(1));
    engine.add_strategy(strategy).unwrap();

    if empty_first_batch {
        engine
            .run(
                Some(transition_ns.into()),
                Some(transition_ns.into()),
                None,
                true,
            )
            .unwrap();
        engine.clear_data();
    }
    engine
        .add_data(
            vec![
                quote_with_size(
                    order_instrument_id,
                    "1000.00",
                    "1001.00",
                    "1",
                    transition_ns + 1,
                ),
                trade(post_id, "110.00", "1", transition_ns + 2),
            ],
            None,
            true,
            true,
        )
        .unwrap();
    let start = (!empty_first_batch).then_some(transition_ns.into());
    engine.run(start, None, None, false).unwrap();
    let cache = engine.kernel().cache.borrow();
    let orders = cache.orders(None, Some(&order_instrument_id), None, None, None);
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].status(), OrderStatus::Filled);
    assert_eq!(orders[0].avg_px(), Some(dec!(1001)));
    assert_eq!(orders[0].filled_qty(), Quantity::from(1));
    let bars = received.borrow();
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].close, Price::from("110.00"));
    assert_eq!(bars[0].ts_init, UnixNanos::from(transition_ns + 2));
}

#[rstest]
#[case::start_at_roll(false, false, None, None)]
#[case::existing_subscription(false, false, None, Some(("1001.00", 0)))]
#[case::subscribe_at_roll(true, false, None, Some(("2001.00", 1)))]
#[case::same_named_actor_timer(true, false, Some("actor"), Some(("1001.00", 0)))]
#[case::kernel_timer(true, false, Some("kernel"), Some(("1001.00", 0)))]
#[case::rearm_kernel_timer(true, false, Some("rearm"), Some(("1001.00", 0)))]
#[case::time_bar_close(false, true, None, None)]
fn test_replay_continuous_future_rolls_before_data_after_transition(
    #[case] subscribe_on_quote: bool,
    #[case] time_bar: bool,
    #[case] timer_at_roll: Option<&str>,
    #[case] expected_fill: Option<(&str, u64)>,
    #[values(BarIntervalType::LeftOpen, BarIntervalType::RightOpen)] interval: BarIntervalType,
) {
    let (mut engine, params, [pre_id, post_id, order_instrument_id]) =
        continuous_future_replay(interval, true);
    let transition_ns = ES_ROLL_NS;
    let bar_type = if time_bar {
        BarType::from("ES.GLBX-1-SECOND-LAST-INTERNAL")
    } else {
        BarType::from("ES.GLBX-1-TICK-LAST-INTERNAL")
    };
    let kernel_alerts = Rc::new(RefCell::new(Vec::new()));
    let rearm = timer_at_roll == Some("rearm");
    let occupied = subscribe_on_quote && timer_at_roll.is_none();
    let start_name = format!("continuous-future-start:{bar_type}:0");

    if occupied || rearm {
        let fired = Rc::clone(&kernel_alerts);
        let clock = Rc::downgrade(&engine.kernel().clock);
        let callback = TimeEventCallback::RustLocal(Rc::new(move |event| {
            fired.borrow_mut().push(event.ts_event);
            if event.ts_event == UnixNanos::from(transition_ns) {
                clock
                    .upgrade()
                    .unwrap()
                    .borrow_mut()
                    .set_time_alert_ns(
                        event.name.as_str(),
                        UnixNanos::from(transition_ns + 1),
                        None,
                        None,
                    )
                    .unwrap();
            }
        }));
        let deadline = if rearm {
            transition_ns
        } else {
            transition_ns + 1
        };
        engine
            .kernel()
            .clock
            .borrow_mut()
            .set_time_alert_ns(&start_name, UnixNanos::from(deadline), Some(callback), None)
            .unwrap();
    }

    if timer_at_roll == Some("kernel") {
        engine
            .kernel()
            .clock
            .borrow_mut()
            .set_time_alert_ns(
                "continuous-future-start:probe",
                UnixNanos::from(transition_ns),
                Some(TimeEventCallback::RustLocal(Rc::new(|_| {}))),
                None,
            )
            .unwrap();
    }

    let actor_timer_at_roll = timer_at_roll == Some("actor");
    let (timer_name, timer_ns) = if actor_timer_at_roll {
        (start_name, transition_ns)
    } else {
        (
            format!("continuous-future-roll:{bar_type}:0"),
            transition_ns + 1,
        )
    };
    let received = Rc::default();
    let bars_at_timer = Rc::default();
    engine
        .add_actor(ContinuousFutureSubscriber {
            core: DataActorCore::new(DataActorConfig::default()),
            bar_type,
            params,
            received: Rc::clone(&received),
            subscribe_on_quote: subscribe_on_quote.then_some(pre_id),
            timer_name,
            timer_ns: UnixNanos::from(timer_ns),
            bars_at_timer: Rc::clone(&bars_at_timer),
        })
        .unwrap();
    let mut data = Vec::new();
    if subscribe_on_quote {
        data.push(quote_with_size(
            pre_id,
            "99.00",
            "100.00",
            "1",
            transition_ns,
        ));
    }

    if time_bar {
        data.push(trade(pre_id, "98.00", "2", transition_ns - 1));
    }
    data.extend([
        trade(pre_id, "100.00", "1", transition_ns),
        trade(post_id, "200.00", "1", transition_ns),
        trade(pre_id, "101.00", "1", transition_ns + 1),
        trade(post_id, "110.00", "1", transition_ns + 1),
    ]);
    engine.add_data(data, None, true, true).unwrap();

    if expected_fill.is_some() {
        // The order is due at the roll, when only the other contracts have data.
        engine
            .add_strategy(OpenOptionOnQuote::new(
                order_instrument_id,
                Quantity::from(1),
            ))
            .unwrap();
        engine
            .add_data(
                vec![
                    quote_with_size(
                        order_instrument_id,
                        "1000.00",
                        "1001.00",
                        "1",
                        transition_ns - 1,
                    ),
                    quote_with_size(
                        order_instrument_id,
                        "2000.00",
                        "2001.00",
                        "1",
                        transition_ns + 1,
                    ),
                ],
                None,
                true,
                true,
            )
            .unwrap();
    }

    let next_close = transition_ns + 1_000_000_000;
    engine
        .run(None, time_bar.then_some(next_close.into()), None, false)
        .unwrap();

    if let Some((price, offset)) = expected_fill {
        let cache = engine.kernel().cache();
        let cache = cache.borrow();
        let positions = cache.positions_open(None, Some(&order_instrument_id), None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].events.len(), 1);
        assert_eq!(positions[0].events[0].last_px, Price::from(price));
        assert_eq!(
            positions[0].events[0].ts_event,
            UnixNanos::from(transition_ns + offset)
        );
    }

    let expected_alerts = if rearm {
        vec![
            UnixNanos::from(transition_ns),
            UnixNanos::from(transition_ns + 1),
        ]
    } else if occupied {
        vec![UnixNanos::from(transition_ns + 1)]
    } else {
        vec![]
    };
    assert_eq!(*kernel_alerts.borrow(), expected_alerts);

    let bar = |open: &str, close: &str, volume: &str, ts: u64| {
        let open = Price::from(open);
        let close = Price::from(close);
        Bar::new(
            bar_type,
            open,
            close,
            open,
            close,
            Quantity::from(volume),
            ts.into(),
            ts.into(),
        )
    };
    let expected = match (time_bar, interval) {
        (false, _) => [
            bar("105.00", "105.00", "1", transition_ns),
            bar("110.00", "110.00", "1", transition_ns + 1),
        ],
        (true, BarIntervalType::LeftOpen) => [
            bar("103.00", "105.00", "3", transition_ns),
            bar("110.00", "110.00", "1", next_close),
        ],
        (true, BarIntervalType::RightOpen) => [
            bar("103.00", "103.00", "2", transition_ns),
            bar("105.00", "110.00", "2", next_close),
        ],
    };
    assert_eq!(*received.borrow(), expected);
    assert_eq!(
        bars_at_timer.get(),
        Some(if time_bar || actor_timer_at_roll {
            1
        } else {
            2
        })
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClockCreation {
    Start,
    Quote,
    Timer,
}

type ClockEvents = Rc<RefCell<Vec<(u8, &'static str, u64)>>>;

#[derive(Debug)]
struct DynamicClockActor {
    core: DataActorCore,
    events: ClockEvents,
    trader: Rc<RefCell<Trader>>,
    instrument_id: InstrumentId,
    creation: ClockCreation,
    generation: u8,
}

impl DataActor for DynamicClockActor {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        let now = self.clock().timestamp_ns().as_u64();

        if self.generation == 0 {
            match self.creation {
                ClockCreation::Start => self.spawn(1)?,
                ClockCreation::Quote => {}
                ClockCreation::Timer => {
                    self.clock().set_time_alert_ns(
                        "create-clock-actor",
                        UnixNanos::from(120),
                        None,
                        Some(false),
                    )?;
                }
            }
        } else {
            self.events
                .borrow_mut()
                .push((self.generation, "start", now));
            let timer_name = format!("dynamic-clock-{}", self.generation);

            let deadline = if self.generation == 1 { now + 20 } else { now };
            self.clock().set_time_alert_ns(
                &timer_name,
                UnixNanos::from(deadline),
                None,
                Some(false),
            )?;
        }

        Ok(())
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        if self.generation == 0 && self.creation == ClockCreation::Quote && quote.ts_init == 110 {
            self.spawn(1)?;
        }

        if self.generation == 1 && quote.ts_init == 160 {
            self.events.borrow_mut().push((
                self.generation,
                "quote",
                self.clock().timestamp_ns().as_u64(),
            ));
        }

        Ok(())
    }

    fn on_time_event(&mut self, _event: &TimeEvent) -> anyhow::Result<()> {
        if self.generation == 0 {
            self.spawn(1)?;
        } else {
            self.events.borrow_mut().push((
                self.generation,
                "timer",
                self.clock().timestamp_ns().as_u64(),
            ));

            if self.generation == 1 {
                self.spawn(2)?;
            }
        }

        Ok(())
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}

impl DynamicClockActor {
    fn spawn(&self, generation: u8) -> anyhow::Result<()> {
        let actor_id = ActorId::from(format!("DynamicClock-{generation}"));

        let actor = Self {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            }),
            events: self.events.clone(),
            trader: self.trader.clone(),
            instrument_id: self.instrument_id,
            creation: self.creation,
            generation,
        };

        Controller::new(self.trader.clone(), None).create_actor(actor, true)?;
        Ok(())
    }
}

nautilus_actor!(DynamicClockActor);

#[rstest]
#[case::startup(ClockCreation::Start, false, 100)]
#[case::quote(ClockCreation::Quote, false, 110)]
#[case::timer(ClockCreation::Timer, false, 120)]
#[case::tail(ClockCreation::Timer, true, 120)]
fn test_dynamic_component_clocks_preserve_replay_order(
    #[case] creation: ClockCreation,
    #[case] tail: bool,
    #[case] creation_ns: u64,
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let mut engine = create_engine_with_message_queue(&crypto_perpetual_ethusdt, false);
    let instrument_id = crypto_perpetual_ethusdt.id();
    let events = Rc::new(RefCell::new(Vec::new()));
    engine
        .add_actor(DynamicClockActor {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(ActorId::from("DynamicClock-0")),
                ..Default::default()
            }),
            events: events.clone(),
            trader: engine.kernel().trader.clone(),
            instrument_id,
            creation,
            generation: 0,
        })
        .unwrap();

    let quotes = if tail {
        vec![110_u64]
    } else {
        vec![110_u64, 160]
    };

    let data = quotes
        .into_iter()
        .map(|timestamp| {
            let ts = UnixNanos::from(timestamp);
            Data::Quote(QuoteTick::new(
                instrument_id,
                Price::from("1000.00"),
                Price::from("1001.00"),
                Quantity::from("1.000"),
                Quantity::from("2.000"),
                ts,
                ts,
            ))
        })
        .collect();

    engine.add_data(data, None, true, true).unwrap();

    engine
        .run(
            Some(UnixNanos::from(100)),
            Some(UnixNanos::from(200)),
            None,
            !tail,
        )
        .unwrap();

    let mut expected = vec![
        (1, "start", creation_ns),
        (1, "timer", creation_ns + 20),
        (2, "start", creation_ns + 20),
        (2, "timer", creation_ns + 20),
    ];

    if !tail {
        expected.push((1, "quote", 160));
    }

    assert_eq!(*events.borrow(), expected);
    let clocks = engine.kernel().trader.borrow().get_component_clocks();
    assert_eq!(clocks.len(), 3);

    for clock in clocks {
        let expected_ns = if tail { creation_ns + 20 } else { 160 };
        assert_eq!(clock.borrow().timestamp_ns().as_u64(), expected_ns);
    }

    engine.dispose();
}
