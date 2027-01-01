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

mod callbacks;
mod data;
mod execution;
#[path = "../../common/engine.rs"]
mod fixtures;
mod funding;
mod lifecycle;
mod options;
mod timers;

use std::{
    cell::{Cell, RefCell},
    fmt::Debug,
    rc::Rc,
};

use indexmap::IndexMap;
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
        CallbackDispatchError, DataActor, DataActorCore, QueuedCallbackScope, callback_failure,
        data_actor::DataActorConfig, drain_callbacks,
    },
    nautilus_actor,
    timer::TimeEvent,
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos};
use nautilus_execution::models::{
    fee::{FeeModelAny, FeeModelHandle, MakerTakerFeeModel},
    latency::{LatencyModelHandle, StaticLatencyModel},
};
use nautilus_indicators::{
    average::ema::ExponentialMovingAverage,
    indicator::{Indicator, MovingAverage},
};
use nautilus_model::{
    accounts::Account,
    data::{
        Bar, BarSpecification, BarType, BookOrder, CustomData, Data, DataType, OrderBookDelta,
        QuoteTick, TradeTick, stubs::StubCustomData,
    },
    enums::{
        AccountType, AggregationSource, AggressorSide, AssetClass, BarAggregation, BookAction,
        BookType, OmsType, OptionKind, OrderSide, PriceType, SettlementType,
    },
    events::PositionClosed,
    identifiers::{ActorId, ExecAlgorithmId, InstrumentId, StrategyId, Symbol, TradeId, Venue},
    instruments::{CryptoPerpetual, Equity, Instrument, InstrumentAny, OptionContract},
    orders::OrderAny,
    types::{Currency, Money, Price, Quantity},
};
use nautilus_trading::{
    ExecutionAlgorithmConfig, ExecutionAlgorithmCore, Strategy, StrategyConfig, StrategyCore,
    nautilus_execution_algorithm, nautilus_strategy,
};
use ustr::Ustr;

pub(super) use self::fixtures::*;

pub(super) fn create_engine_with_message_queue(
    instrument: &CryptoPerpetual,
    use_message_queue: bool,
) -> BacktestEngine {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(instrument.id().venue)
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .use_message_queue(use_message_queue)
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();
    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(instrument.clone()))
        .unwrap();
    engine
}

pub(super) struct EmptyStrategy {
    core: StrategyCore,
}

impl EmptyStrategy {
    pub(super) fn new() -> Self {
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

pub(super) struct FailingStartStrategy {
    core: StrategyCore,
    fail_dispatch: bool,
}

impl FailingStartStrategy {
    pub(super) fn new(fail_dispatch: bool) -> Self {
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

pub(super) struct EmptyActor {
    core: DataActorCore,
}

impl EmptyActor {
    pub(super) fn new() -> Self {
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

pub(super) struct CustomDataRecorder {
    core: DataActorCore,
    data_type: DataType,
    received: Rc<RefCell<Vec<i64>>>,
}

impl CustomDataRecorder {
    pub(super) fn new(data_type: DataType, received: Rc<RefCell<Vec<i64>>>) -> Self {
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

pub(super) struct RecurringTimerShutdownActor {
    core: DataActorCore,
    fired: Rc<Cell<u32>>,
}

impl RecurringTimerShutdownActor {
    pub(super) fn new(fired: Rc<Cell<u32>>) -> Self {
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

pub(super) struct EmptyExecutionAlgorithm {
    core: ExecutionAlgorithmCore,
}

impl EmptyExecutionAlgorithm {
    pub(super) fn new() -> Self {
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

pub(super) struct EmaCross {
    core: StrategyCore,
    instrument_id: InstrumentId,
    trade_size: Quantity,
    ema_fast: ExponentialMovingAverage,
    ema_slow: ExponentialMovingAverage,
    prev_fast_above: Option<bool>,
}

impl EmaCross {
    pub(super) fn new(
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

pub(super) struct TwapOrderStrategy {
    core: StrategyCore,
    instrument_id: InstrumentId,
    exec_algorithm_id: ExecAlgorithmId,
    quantity: Quantity,
    horizon_secs: u64,
    submitted: bool,
    pub(super) submit_on_stop: bool,
}

impl TwapOrderStrategy {
    pub(super) fn new(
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

pub(super) struct SnapshotNettingFlip {
    core: StrategyCore,
    instrument_id: InstrumentId,
    trade_size: Quantity,
    tick_count: usize,
}

impl SnapshotNettingFlip {
    pub(super) fn new(instrument_id: InstrumentId, trade_size: Quantity) -> Self {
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

pub(super) struct OpenOptionOnQuote {
    core: StrategyCore,
    instrument_id: InstrumentId,
    trade_size: Quantity,
    order_side: OrderSide,
    opened: bool,
    exit_at: Option<UnixNanos>,
}

impl OpenOptionOnQuote {
    pub(super) fn new(instrument_id: InstrumentId, trade_size: Quantity) -> Self {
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

pub(super) fn create_engine() -> BacktestEngine {
    create_engine_with_fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
}

pub(super) fn create_engine_with_fee_model(fee_model: FeeModelHandle) -> BacktestEngine {
    create_engine_with_config(BacktestEngineConfig::default(), fee_model)
}

pub(super) fn create_engine_with_config(
    config: BacktestEngineConfig,
    fee_model: FeeModelHandle,
) -> BacktestEngine {
    create_engine_with_modules(config, fee_model, Vec::new())
}

pub(super) fn create_engine_with_modules(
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

pub(super) fn create_eur_base_margin_engine() -> BacktestEngine {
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

pub(super) fn quote_tick(instrument_id: InstrumentId, bid: &str, ask: &str, ts: u64) -> QuoteTick {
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

pub(super) fn quote(instrument_id: InstrumentId, bid: &str, ask: &str, ts: u64) -> Data {
    Data::Quote(quote_tick(instrument_id, bid, ask, ts))
}

pub(super) fn trade(instrument_id: InstrumentId, price: &str, size: &str, ts: u64) -> Data {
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

pub(super) fn option_underlying_equity(venue: Venue) -> InstrumentAny {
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

pub(super) fn option_contract(venue: Venue, expiration_ns: UnixNanos) -> InstrumentAny {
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

pub(super) fn quote_with_size(
    instrument_id: InstrumentId,
    bid: &str,
    ask: &str,
    size: &str,
    ts: u64,
) -> Data {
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

pub(super) fn bid_delta(instrument_id: InstrumentId, price: &str, sequence: u64, ts: u64) -> Data {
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

pub(super) fn bar_with_aggregation(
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

pub(super) fn latch_callback_failure() {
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

pub(super) fn create_engine_with_latency(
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

pub(super) fn account_total(
    engine: &BacktestEngine,
    venue: &str,
    currency: Currency,
) -> Option<Money> {
    engine
        .kernel()
        .cache
        .borrow()
        .account_for_venue(&Venue::from(venue))
        .unwrap()
        .balance_total(Some(currency))
}

pub(super) fn perpetual_with_venue(base: &CryptoPerpetual, venue: Venue) -> CryptoPerpetual {
    let mut copy = base.clone();
    copy.id = InstrumentId::new(base.raw_symbol, venue);
    copy
}

pub(super) struct ShutdownOnTick {
    core: StrategyCore,
    instrument_id: InstrumentId,
    shutdown_after: usize,
    tick_count: usize,
}

impl ShutdownOnTick {
    pub(super) fn new(instrument_id: InstrumentId, shutdown_after: usize) -> Self {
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

pub(super) struct CloseOnStop {
    pub(super) core: StrategyCore,
    instrument_id: InstrumentId,
    trade_size: Quantity,
    opened: bool,
    pub(super) finalize_on_close: bool,
}

impl CloseOnStop {
    pub(super) fn new(instrument_id: InstrumentId, trade_size: Quantity) -> Self {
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
