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
    rc::Rc,
    str::FromStr,
};

use ahash::AHashMap;
use jiff::{
    civil::{Date, Time, Weekday},
    tz::TimeZone,
};
use log::{Level, LevelFilter};
use nautilus_backtest::{
    config::SimulatedVenueConfig,
    exchange::SimulatedExchange,
    execution_client::BacktestExecutionClient,
    modules::{
        AccountAdjustmentError, AccountAdjustmentOutcome, CfdSwapModule, CfdSwapRate,
        ExchangeContext, FXRolloverInterestModule, SimulationModule, SimulationModuleAny,
        SimulationModuleHandle, SimulationModuleResult, fx_rollover::InterestRateRecord,
    },
};
use nautilus_common::{
    cache::Cache,
    clock::VirtualClock,
    messages::execution::{CancelAllOrders, TradingCommand},
    msgbus::{self, TypedHandler, stubs::get_typed_message_saving_handler},
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos, datetime::get_timezone};
use nautilus_execution::models::{
    fee::{FeeModelAny, MakerTakerFeeModel},
    latency::{LatencyModelHandle, StaticLatencyModel},
};
use nautilus_model::{
    data::{
        DEPTH_INLINE_LEN, Data, InstrumentStatus, OrderBookDeltas, QuoteTick,
        stubs::{stub_deltas, stub_depth, stub_depth10},
    },
    enums::{AccountType, BookType, MarketStatusAction, OmsType, OrderSide, OrderType},
    events::AccountState,
    identifiers::{
        AccountId, InstrumentId, PositionId, StrategyId, Symbol, TradeId, TraderId, Venue,
    },
    instruments::{
        CryptoPerpetual, CurrencyPair, Equity, Instrument, InstrumentAny,
        stubs::{
            audusd_sim, cfd_gold, crypto_perpetual_ethusdt, default_fx_ccy, equity_aapl, gbpusd_sim,
        },
    },
    orders::{OrderTestBuilder, stubs::TestOrderEventStubs},
    position::Position,
    stubs::TestDefault,
    types::{Currency, Money, Price, Quantity},
};
use rstest::rstest;
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;

use super::{add_fx_position, add_fx_quote, get_exchange, pre_populate_margin_account};
use crate::{start_log_capture, start_log_capture_with_level};

#[derive(Clone)]
struct MockModuleCounts {
    pre_process: Rc<Cell<u32>>,
    process: Rc<Cell<u32>>,
    reset: Rc<Cell<u32>>,
    log_diagnostics: Rc<Cell<u32>>,
}

impl MockModuleCounts {
    fn new() -> Self {
        Self {
            pre_process: Rc::new(Cell::new(0)),
            process: Rc::new(Cell::new(0)),
            reset: Rc::new(Cell::new(0)),
            log_diagnostics: Rc::new(Cell::new(0)),
        }
    }
}

struct MockSimulationModule {
    counts: MockModuleCounts,
    expected_data: Option<serde_json::Value>,
}

struct AdjustmentSimulationModule {
    label: &'static str,
    adjustments: Vec<Money>,
    outcomes: Rc<RefCell<Vec<AccountAdjustmentOutcome>>>,
    sequence: Rc<RefCell<Vec<String>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailingModuleHook {
    PreProcess,
    Process,
    Acknowledge,
    LogDiagnostics,
    Reset,
}

#[derive(Debug)]
struct FailingSimulationModule {
    hook: FailingModuleHook,
}

impl SimulationModule for FailingSimulationModule {
    fn pre_process(&self, _data: &Data) -> anyhow::Result<()> {
        if self.hook == FailingModuleHook::PreProcess {
            anyhow::bail!("module boom");
        }

        Ok(())
    }

    fn process(
        &self,
        _ts_now: UnixNanos,
        _ctx: &ExchangeContext,
    ) -> anyhow::Result<SimulationModuleResult> {
        if self.hook == FailingModuleHook::Process {
            anyhow::bail!("module boom");
        }

        Ok(if self.hook == FailingModuleHook::Acknowledge {
            SimulationModuleResult::Completed(Vec::new())
        } else {
            SimulationModuleResult::NotReady
        })
    }

    fn acknowledge(&self, _outcomes: &[AccountAdjustmentOutcome]) -> anyhow::Result<()> {
        if self.hook == FailingModuleHook::Acknowledge {
            anyhow::bail!("module boom");
        }

        Ok(())
    }

    fn log_diagnostics(&self) -> anyhow::Result<()> {
        if self.hook == FailingModuleHook::LogDiagnostics {
            anyhow::bail!("module boom");
        }

        Ok(())
    }

    fn reset(&self) -> anyhow::Result<()> {
        if self.hook == FailingModuleHook::Reset {
            anyhow::bail!("module boom");
        }

        Ok(())
    }
}

impl SimulationModule for AdjustmentSimulationModule {
    fn pre_process(&self, _data: &Data) -> anyhow::Result<()> {
        Ok(())
    }

    fn process(
        &self,
        _ts_now: UnixNanos,
        _ctx: &ExchangeContext,
    ) -> anyhow::Result<SimulationModuleResult> {
        self.sequence
            .borrow_mut()
            .push(format!("process-{}", self.label));

        Ok(SimulationModuleResult::Completed(self.adjustments.clone()))
    }

    fn acknowledge(&self, outcomes: &[AccountAdjustmentOutcome]) -> anyhow::Result<()> {
        self.outcomes.borrow_mut().extend_from_slice(outcomes);
        Ok(())
    }

    fn log_diagnostics(&self) -> anyhow::Result<()> {
        Ok(())
    }

    fn reset(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

impl MockSimulationModule {
    fn new(counts: MockModuleCounts) -> Self {
        Self {
            counts,
            expected_data: None,
        }
    }
}

impl SimulationModule for MockSimulationModule {
    fn pre_process(&self, data: &Data) -> anyhow::Result<()> {
        if let Some(expected_data) = &self.expected_data {
            let received = serde_json::to_value(data)?;
            anyhow::ensure!(
                &received == expected_data,
                "Expected simulation module payload {expected_data}, was {received}"
            );
        }

        self.counts
            .pre_process
            .set(self.counts.pre_process.get() + 1);
        Ok(())
    }

    fn process(
        &self,
        _ts_now: UnixNanos,
        _ctx: &ExchangeContext,
    ) -> anyhow::Result<SimulationModuleResult> {
        self.counts.process.set(self.counts.process.get() + 1);
        Ok(SimulationModuleResult::Completed(Vec::new()))
    }

    fn acknowledge(&self, _outcomes: &[AccountAdjustmentOutcome]) -> anyhow::Result<()> {
        Ok(())
    }

    fn log_diagnostics(&self) -> anyhow::Result<()> {
        self.counts
            .log_diagnostics
            .set(self.counts.log_diagnostics.get() + 1);
        Ok(())
    }

    fn reset(&self) -> anyhow::Result<()> {
        self.counts.reset.set(self.counts.reset.get() + 1);
        Ok(())
    }
}

fn get_exchange_with_module(
    venue: Venue,
    counts: MockModuleCounts,
) -> Rc<RefCell<SimulatedExchange>> {
    get_exchange_with_modules(
        venue,
        vec![SimulationModuleHandle::new(MockSimulationModule::new(
            counts,
        ))],
    )
}

fn get_exchange_with_modules(
    venue: Venue,
    modules: Vec<SimulationModuleHandle>,
) -> Rc<RefCell<SimulatedExchange>> {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    // Register msgbus handler so generate_account_state works during reset
    let (handler, _saving_handler) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), handler);

    let config = SimulatedVenueConfig::builder()
        .venue(venue)
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::new(1000.0, Currency::USD())])
        .default_leverage(Decimal::ONE)
        .modules(modules)
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();

    let exchange = Rc::new(RefCell::new(
        SimulatedExchange::new(config, cache.clone(), clock).unwrap(),
    ));

    let exec_clock = VirtualClock::new();

    let execution_client = BacktestExecutionClient::new(
        TraderId::test_default(),
        AccountId::test_default(),
        &exchange,
        cache,
        Rc::new(RefCell::new(exec_clock)),
        None,
        None,
    );

    exchange
        .borrow_mut()
        .register_client(Rc::new(execution_client));

    exchange
}

#[rstest]
#[case::deltas(Data::from(stub_deltas()))]
#[case::depth(Data::from(stub_depth10()))]
#[case::deep_book(Data::from(stub_depth(DEPTH_INLINE_LEN + 1)))]
fn test_module_pre_process_receives_book_data(equity_aapl: Equity, #[case] data: Data) {
    let counts = MockModuleCounts::new();

    // Book-order equality compares IDs, so compare the complete serialized payload
    let expected_data = serde_json::to_value(&data).unwrap();

    let module = SimulationModuleHandle::new(MockSimulationModule {
        counts: counts.clone(),
        expected_data: Some(expected_data),
    });

    let exchange = get_exchange_with_modules(equity_aapl.id.venue, vec![module]);
    let instrument = InstrumentAny::Equity(equity_aapl);
    exchange.borrow_mut().add_instrument(instrument).unwrap();
    match &data {
        Data::BookDeltas(deltas) => exchange.borrow_mut().process_order_book_deltas(deltas),
        Data::BookDepth(depth) => exchange.borrow_mut().process_order_book_depth(depth),
        _ => unreachable!("expected book data"),
    }
    .unwrap();

    assert_eq!(counts.pre_process.get(), 1);
    assert_eq!(counts.process.get(), 0);
}

#[rstest]
fn test_book_data_reports_latched_latency_error_without_modules(
    equity_aapl: Equity,
    stub_deltas: OrderBookDeltas,
) {
    let instrument_id = equity_aapl.id;
    let exchange = get_exchange(
        instrument_id.venue,
        AccountType::Margin,
        BookType::L2_MBP,
        None,
    );
    let instrument = InstrumentAny::Equity(equity_aapl);
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    let latency_model = StaticLatencyModel::new(
        DurationNanos::new(1),
        DurationNanos::default(),
        DurationNanos::default(),
        DurationNanos::default(),
    );

    let latency_model = LatencyModelHandle::new(latency_model);
    exchange.borrow_mut().set_latency_model(latency_model);

    let command = CancelAllOrders::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        instrument_id,
        None,
        UUID4::default(),
        UnixNanos::from(u64::MAX),
        None,
        None,
        None,
    );

    let command = TradingCommand::CancelAllOrders(command);
    exchange.borrow_mut().send(command);

    let error = exchange
        .borrow_mut()
        .process_order_book_deltas(&stub_deltas)
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Simulation callback failure requires exchange reset: Latency model failed: Latency arrival timestamp exceeds u64 nanoseconds"
    );
}

#[rstest]
#[case(FailingModuleHook::PreProcess, "pre_process")]
#[case(FailingModuleHook::Process, "process")]
#[case(FailingModuleHook::Acknowledge, "acknowledge")]
#[case(FailingModuleHook::LogDiagnostics, "log_diagnostics")]
#[case(FailingModuleHook::Reset, "reset")]
fn test_module_hook_failures_propagate_with_context(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] hook: FailingModuleHook,
    #[case] method: &str,
) {
    let exchange = get_exchange_with_modules(
        Venue::new("BINANCE"),
        vec![SimulationModuleHandle::new(FailingSimulationModule {
            hook,
        })],
    );
    exchange
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(
            crypto_perpetual_ethusdt.clone(),
        ))
        .unwrap();

    let quote = QuoteTick::new(
        crypto_perpetual_ethusdt.id,
        Price::from("1000.00"),
        Price::from("1001.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let result = match hook {
        FailingModuleHook::PreProcess => exchange.borrow_mut().process_quote_tick(&quote),
        FailingModuleHook::Process | FailingModuleHook::Acknowledge => {
            exchange.borrow_mut().process_modules(UnixNanos::default())
        }
        FailingModuleHook::LogDiagnostics => exchange.borrow().log_diagnostics(),
        FailingModuleHook::Reset => exchange.borrow_mut().reset(),
    };

    let method_error = format!("Simulation module 0 {method} failed: module boom");

    let expected = if hook == FailingModuleHook::Reset {
        format!("Simulation callback failure requires exchange reset: {method_error}")
    } else {
        method_error.clone()
    };

    assert_eq!(result.unwrap_err().to_string(), expected);

    if hook != FailingModuleHook::LogDiagnostics {
        assert_eq!(
            exchange
                .borrow_mut()
                .process_modules(UnixNanos::default())
                .unwrap_err()
                .to_string(),
            format!("Simulation callback failure requires exchange reset: {method_error}")
        );
    }
}

#[rstest]
fn test_module_pre_process_called_on_instrument_status(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let counts = MockModuleCounts::new();
    let exchange = get_exchange_with_module(Venue::new("BINANCE"), counts.clone());
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    let status = InstrumentStatus::new(
        crypto_perpetual_ethusdt.id,
        MarketStatusAction::Close,
        UnixNanos::from(1),
        UnixNanos::from(1),
        None,
        None,
        None,
        None,
        None,
    );

    exchange
        .borrow_mut()
        .process_instrument_status(status)
        .unwrap();

    assert_eq!(counts.pre_process.get(), 1);
    assert_eq!(counts.process.get(), 0);
}

#[rstest]
#[case(true, true)]
#[case(false, false)]
fn test_process_modules_skips_when_account_adjustments_are_unavailable(
    #[case] frozen_account: bool,
    #[case] register_client: bool,
) {
    let outcomes = Rc::new(RefCell::new(Vec::new()));
    let sequence = Rc::new(RefCell::new(Vec::new()));
    let modules = vec![SimulationModuleHandle::new(AdjustmentSimulationModule {
        label: "guarded",
        adjustments: vec![Money::from("1 USD")],
        outcomes: outcomes.clone(),
        sequence: sequence.clone(),
    })];
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let config = SimulatedVenueConfig::builder()
        .venue(Venue::new("SIM"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1000 USD")])
        .default_leverage(Decimal::ONE)
        .modules(modules)
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .frozen_account(frozen_account)
        .build()
        .unwrap();

    let exchange = Rc::new(RefCell::new(
        SimulatedExchange::new(config, cache.clone(), clock.clone()).unwrap(),
    ));

    if register_client {
        let execution_client = BacktestExecutionClient::new(
            TraderId::test_default(),
            AccountId::test_default(),
            &exchange,
            cache,
            clock,
            None,
            Some(frozen_account),
        );

        exchange
            .borrow_mut()
            .register_client(Rc::new(execution_client));
    }

    let (handler, account_saver) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), handler);

    exchange
        .borrow_mut()
        .process_modules(UnixNanos::from(100))
        .unwrap();

    assert!(
        sequence.borrow().is_empty(),
        "module processing must be skipped"
    );
    assert!(
        outcomes.borrow().is_empty(),
        "module acknowledgement must be skipped"
    );
    assert!(account_saver.get_messages().is_empty());
}

#[rstest]
fn test_process_modules_forwards_real_outcomes_after_shared_snapshot() {
    let first_outcomes = Rc::new(RefCell::new(Vec::new()));
    let second_outcomes = Rc::new(RefCell::new(Vec::new()));
    let sequence = Rc::new(RefCell::new(Vec::new()));
    let modules = vec![
        SimulationModuleHandle::new(AdjustmentSimulationModule {
            label: "first",
            adjustments: vec![Money::from("1 USD"), Money::from("1 AUD")],
            outcomes: first_outcomes.clone(),
            sequence: sequence.clone(),
        }),
        SimulationModuleHandle::new(AdjustmentSimulationModule {
            label: "second",
            adjustments: Vec::new(),
            outcomes: second_outcomes.clone(),
            sequence: sequence.clone(),
        }),
    ];
    let exchange = get_exchange_with_modules(Venue::new("SIM"), modules);
    let cache = exchange.borrow().cache().clone();
    pre_populate_margin_account(&mut cache.borrow_mut(), "SIM-001");

    // The saving handler registered by the fixture never applies account
    // state back to the cache, so a balance probe cannot distinguish the
    // processing orders. Record the account-state EMISSION instead: the
    // successful USD adjustment emits exactly one AccountState, and under
    // the shared-snapshot contract it must come after every module's
    // process call, not between them.
    let handler_sequence = sequence.clone();
    msgbus::register_account_state_endpoint(
        "Portfolio.update_account".into(),
        TypedHandler::from(move |_: &AccountState| {
            handler_sequence
                .borrow_mut()
                .push("account-state".to_string());
        }),
    );

    exchange
        .borrow_mut()
        .process_modules(UnixNanos::from(100))
        .unwrap();

    assert_eq!(
        *first_outcomes.borrow(),
        vec![
            AccountAdjustmentOutcome::Applied,
            AccountAdjustmentOutcome::Failed(AccountAdjustmentError::MissingBalance(
                Currency::AUD()
            )),
        ]
    );
    assert!(second_outcomes.borrow().is_empty());
    assert_eq!(
        *sequence.borrow(),
        vec!["process-first", "process-second", "account-state"],
        "all modules must process against the same pre-adjustment snapshot, \
         with adjustments applied only after the read-only phase"
    );
}

fn rollover_records() -> Vec<InterestRateRecord> {
    ["2020-01", "2021-01"]
        .into_iter()
        .flat_map(|time| {
            [
                InterestRateRecord {
                    location: "AUS".to_string(),
                    time: time.to_string(),
                    value: dec!(0.75),
                },
                InterestRateRecord {
                    location: "GBR".to_string(),
                    time: time.to_string(),
                    value: dec!(0.50),
                },
                InterestRateRecord {
                    location: "USA".to_string(),
                    time: time.to_string(),
                    value: dec!(1.50),
                },
            ]
        })
        .collect()
}

fn rollover_timestamp(year: i32, month: u32, day: u32) -> UnixNanos {
    let timezone = get_timezone("America/New_York").unwrap();
    let datetime = Date::new(
        i16::try_from(year).unwrap(),
        i8::try_from(month).unwrap(),
        i8::try_from(day).unwrap(),
    )
    .unwrap()
    .at(17, 1, 0, 0);
    let timestamp = timezone
        .to_ambiguous_timestamp(datetime)
        .unambiguous()
        .unwrap()
        .as_nanosecond();
    let timestamp = u64::try_from(timestamp).unwrap();
    UnixNanos::from(timestamp)
}

fn process_rollover(
    module: &FXRolloverInterestModule,
    exchange: &Rc<RefCell<SimulatedExchange>>,
    cache: &Rc<RefCell<Cache>>,
    instruments: &AHashMap<InstrumentId, InstrumentAny>,
    ts_now: UnixNanos,
) -> Vec<Money> {
    let exchange = exchange.borrow();
    let cache = cache.borrow();

    let ctx = ExchangeContext {
        venue: Venue::new("SIM"),
        base_currency: None,
        instruments,
        matching_engines: exchange.get_matching_engines(),
        cache: &cache,
    };

    match module.process(ts_now, &ctx).unwrap() {
        SimulationModuleResult::NotReady => Vec::new(),
        SimulationModuleResult::Completed(adjustments) => {
            module
                .acknowledge(&vec![AccountAdjustmentOutcome::Applied; adjustments.len()])
                .unwrap();
            adjustments
        }
    }
}

fn rollover_amount(numerator: i32) -> Money {
    let amount = (Decimal::from(numerator) / Decimal::from(365)).round_dp_with_strategy(
        u32::from(Currency::USD().precision),
        RoundingStrategy::MidpointNearestEven,
    );
    Money::from_decimal_exact(amount, Currency::USD()).unwrap()
}

fn cfd_rollover_timestamp(year: i16, month: i8, day: i8) -> UnixNanos {
    let timestamp = Date::new(year, month, day)
        .unwrap()
        .to_datetime(Time::constant(17, 1, 0, 0))
        .to_zoned(TimeZone::UTC)
        .unwrap()
        .timestamp()
        .as_nanosecond();
    UnixNanos::from(u64::try_from(timestamp).unwrap())
}

fn add_cfd_position(cache: &mut Cache, instrument: &InstrumentAny, side: OrderSide) {
    cache.add_instrument(instrument.clone()).unwrap();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(side)
        .quantity(Quantity::from("2"))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        instrument,
        Some(TradeId::from("T-CFD-SWAP")),
        Some(PositionId::from("P-CFD-SWAP")),
        Some(Price::from("2000.00")),
        Some(Quantity::from("2")),
        None,
        Some(Money::from("0 USD")),
        Some(UnixNanos::from(1)),
        Some(AccountId::from("SIM-001")),
    );
    let position = Position::new(instrument, fill.into());
    cache.add_position(&position, OmsType::Netting).unwrap();
}

#[rstest]
#[case(OrderSide::Buy, 16, "999.60 USD")]
#[case(OrderSide::Sell, 16, "1000.80 USD")]
#[case(OrderSide::Buy, 17, "998.80 USD")]
#[case(OrderSide::Sell, 17, "1002.40 USD")]
fn test_cfd_swap_exact_long_short_and_triple_roll_balances(
    #[case] side: OrderSide,
    #[case] day: i8,
    #[case] expected_balance: &str,
) {
    let instrument = InstrumentAny::Cfd(cfd_gold());

    let module = CfdSwapModule::new(
        vec![CfdSwapRate::new(
            instrument.id(),
            Decimal::from_str("-0.0001").unwrap(),
            Decimal::from_str("0.0002").unwrap(),
        )],
        Time::constant(17, 0, 0, 0),
        Weekday::Friday,
    );

    let modules = vec![SimulationModuleHandle::from(SimulationModuleAny::CfdSwap(
        module,
    ))];
    let exchange = get_exchange_with_modules(Venue::new("SIM"), modules);
    let cache = exchange.borrow().cache().clone();
    pre_populate_margin_account(&mut cache.borrow_mut(), "SIM-001");
    add_cfd_position(&mut cache.borrow_mut(), &instrument, side);
    exchange
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    let quote = QuoteTick::new(
        instrument.id(),
        Price::from("1999.00"),
        Price::from("2001.00"),
        Quantity::from("10"),
        Quantity::from("10"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );

    exchange.borrow_mut().process_quote_tick(&quote).unwrap();

    let (handler, saver) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), handler);
    exchange
        .borrow_mut()
        .process_modules(cfd_rollover_timestamp(2020, 1, day))
        .unwrap();

    let states = saver.get_messages();

    let [state] = states.as_slice() else {
        panic!("expected one CFD swap account state for {side}");
    };

    assert_eq!(state.balances[0].total, Money::from(expected_balance));
    assert_eq!(state.balances[0].free, Money::from(expected_balance));
    assert_eq!(state.balances[0].locked, Money::from("0 USD"));
}

#[rstest]
#[case::new_york_standard_time("America/New_York", 17, 0, "2020-01-15T22:00:00Z", "-1.20 USD")]
#[case::new_york_daylight_saving_time(
    "America/New_York",
    17,
    0,
    "2020-07-15T21:00:00Z",
    "-1.20 USD"
)]
#[case::local_date_ahead_of_utc("Asia/Tokyo", 7, 0, "2020-01-14T22:00:00Z", "-1.20 USD")]
#[case::rollover_time_in_gap("Africa/Cairo", 0, 30, "2024-04-25T22:30:00Z", "-0.40 USD")]
#[case::rollover_time_in_fold("Africa/Cairo", 23, 30, "2024-10-31T20:30:00Z", "-0.40 USD")]
fn test_cfd_swap_rolls_over_at_local_time_in_time_zone(
    #[case] time_zone: &str,
    #[case] hour: i8,
    #[case] minute: i8,
    #[case] rollover: &str,
    #[case] expected_swap: &str,
) {
    let instrument = InstrumentAny::Cfd(cfd_gold());
    let instrument_id = instrument.id();
    let module = CfdSwapModule::new_with_time_zone(
        vec![CfdSwapRate::new(
            instrument_id,
            Decimal::from_str("-0.0001").unwrap(),
            Decimal::from_str("0.0002").unwrap(),
        )],
        Time::constant(hour, minute, 0, 0),
        Weekday::Wednesday,
        get_timezone(time_zone).unwrap(),
    );
    let exchange = get_exchange(
        Venue::new("SIM"),
        AccountType::Margin,
        BookType::L1_MBP,
        None,
    );
    let cache = exchange.borrow().cache().clone();
    add_cfd_position(&mut cache.borrow_mut(), &instrument, OrderSide::Buy);
    exchange
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    add_fx_quote(&exchange, &cache, instrument_id, "1999.00", "2001.00");
    let instruments = AHashMap::from_iter([(instrument_id, instrument)]);
    let rollover = UnixNanos::from(rollover);

    let process = |ts_now| {
        let exchange = exchange.borrow();
        let cache = cache.borrow();
        module
            .process(
                ts_now,
                &ExchangeContext {
                    venue: Venue::new("SIM"),
                    base_currency: None,
                    instruments: &instruments,
                    matching_engines: exchange.get_matching_engines(),
                    cache: &cache,
                },
            )
            .unwrap()
    };

    assert_eq!(
        process(rollover - DurationNanos::from_mins(1)),
        SimulationModuleResult::NotReady
    );
    assert_eq!(
        process(rollover),
        SimulationModuleResult::Completed(vec![Money::from(expected_swap)])
    );
}

#[rstest]
fn test_cfd_swap_price_and_acknowledgement_retry_and_reset_isolation() {
    let log_capture = start_log_capture();

    let instrument = InstrumentAny::Cfd(cfd_gold());
    let instrument_id = instrument.id();

    let module = SimulationModuleHandle::new(CfdSwapModule::new(
        vec![CfdSwapRate::new(
            instrument_id,
            Decimal::from_str("-0.0001").unwrap(),
            Decimal::from_str("0.0002").unwrap(),
        )],
        Time::constant(17, 0, 0, 0),
        Weekday::Friday,
    ));

    let exchange = get_exchange(
        Venue::new("SIM"),
        AccountType::Margin,
        BookType::L1_MBP,
        None,
    );
    let cache = exchange.borrow().cache().clone();
    add_cfd_position(&mut cache.borrow_mut(), &instrument, OrderSide::Buy);
    exchange
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    let instruments = AHashMap::from_iter([(instrument_id, instrument)]);
    let ts_now = cfd_rollover_timestamp(2020, 1, 16);

    let process = || {
        let exchange = exchange.borrow();
        let cache = cache.borrow();
        module
            .process(
                ts_now,
                &ExchangeContext {
                    venue: Venue::new("SIM"),
                    base_currency: None,
                    instruments: &instruments,
                    matching_engines: exchange.get_matching_engines(),
                    cache: &cache,
                },
            )
            .unwrap()
    };

    assert_eq!(process(), SimulationModuleResult::NotReady);
    assert_eq!(process(), SimulationModuleResult::NotReady);
    let messages = log_capture.messages();
    assert_eq!(
        messages
            .iter()
            .filter(|(level, message)| {
                *level == Level::Warn
                    && message
                        .contains("Cannot calculate CFD swap for GOLD-CFD.SIM: no settlement price")
            })
            .count(),
        1,
        "captured messages: {messages:?}"
    );
    exchange
        .borrow_mut()
        .process_quote_tick(&QuoteTick::new(
            instrument_id,
            Price::from("1999.00"),
            Price::from("2001.00"),
            Quantity::from("10"),
            Quantity::from("10"),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();

    let expected = SimulationModuleResult::Completed(vec![Money::from("-0.40 USD")]);
    assert_eq!(process(), expected);
    module
        .acknowledge(&[AccountAdjustmentOutcome::Failed(
            AccountAdjustmentError::TotalOverflow(Currency::USD()),
        )])
        .unwrap();
    assert_eq!(process(), expected);
    module
        .acknowledge(&[AccountAdjustmentOutcome::Applied])
        .unwrap();
    assert_eq!(process(), SimulationModuleResult::NotReady);

    module.reset().unwrap();
    assert_eq!(process(), expected);
}

#[rstest]
fn test_cfd_swap_converts_to_single_currency_account_base(gbpusd_sim: CurrencyPair) {
    let log_capture = start_log_capture();
    let cfd = InstrumentAny::Cfd(cfd_gold());
    let cfd_id = cfd.id();
    let xrate_instrument = InstrumentAny::CurrencyPair(gbpusd_sim);
    let mut raw_cache = Cache::default();
    add_cfd_position(&mut raw_cache, &cfd, OrderSide::Buy);
    raw_cache.add_instrument(xrate_instrument.clone()).unwrap();
    let cache = Rc::new(RefCell::new(raw_cache));
    let exchange = get_exchange(
        Venue::new("SIM"),
        AccountType::Margin,
        BookType::L1_MBP,
        Some(cache.clone()),
    );
    exchange.borrow_mut().add_instrument(cfd.clone()).unwrap();
    exchange
        .borrow_mut()
        .add_instrument(xrate_instrument.clone())
        .unwrap();
    exchange
        .borrow_mut()
        .process_quote_tick(&QuoteTick::new(
            cfd_id,
            Price::from("1999.00"),
            Price::from("2001.00"),
            Quantity::from("10"),
            Quantity::from("10"),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();
    let xrate_instrument_id = xrate_instrument.id();
    let instruments = AHashMap::from_iter([(cfd_id, cfd), (xrate_instrument_id, xrate_instrument)]);

    let module = CfdSwapModule::new(
        vec![CfdSwapRate::new(
            cfd_id,
            Decimal::from_str("-0.0001").unwrap(),
            Decimal::from_str("0.0002").unwrap(),
        )],
        Time::constant(17, 0, 0, 0),
        Weekday::Friday,
    );

    let process = || {
        let exchange = exchange.borrow();
        let cache = cache.borrow();
        module
            .process(
                cfd_rollover_timestamp(2020, 1, 16),
                &ExchangeContext {
                    venue: Venue::new("SIM"),
                    base_currency: Some(Currency::GBP()),
                    instruments: &instruments,
                    matching_engines: exchange.get_matching_engines(),
                    cache: &cache,
                },
            )
            .unwrap()
    };

    let without_xrate = [process(), process()];
    let xrate_warnings = log_capture
        .messages()
        .into_iter()
        .filter(|(level, message)| *level == Level::Warn && message.contains("exchange rate"))
        .map(|(_, message)| message)
        .collect::<Vec<_>>();
    add_fx_quote(&exchange, &cache, xrate_instrument_id, "2.00000", "2.00000");

    assert_eq!(
        without_xrate,
        [
            SimulationModuleResult::NotReady,
            SimulationModuleResult::NotReady
        ]
    );
    assert_eq!(
        xrate_warnings,
        [
            "Cannot calculate CFD swap for GOLD-CFD.SIM: exchange rate from USD to GBP: Quote maps must not be empty"
        ]
    );
    assert_eq!(
        process(),
        SimulationModuleResult::Completed(vec![Money::from("-0.20 GBP")])
    );
}

#[rstest]
fn test_fx_rollover_retries_after_quote_arrives(audusd_sim: CurrencyPair) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let mut raw_cache = Cache::default();
    add_fx_position(
        &mut raw_cache,
        &instrument,
        "T-ROLLOVER-RETRY",
        "100000",
        "1.00000",
    );
    let cache = Rc::new(RefCell::new(raw_cache));
    let exchange = get_exchange(
        Venue::new("SIM"),
        AccountType::Margin,
        BookType::L1_MBP,
        Some(cache.clone()),
    );
    exchange
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    let instruments = AHashMap::from([(instrument.id(), instrument.clone())]);
    let module = FXRolloverInterestModule::new(rollover_records());
    let rollover = rollover_timestamp(2020, 1, 15);

    assert!(process_rollover(&module, &exchange, &cache, &instruments, rollover).is_empty());

    add_fx_quote(&exchange, &cache, instrument.id(), "0.99990", "1.00010");
    assert_eq!(
        process_rollover(
            &module,
            &exchange,
            &cache,
            &instruments,
            rollover + DurationNanos::new(1),
        )
        .len(),
        1
    );
    assert!(
        process_rollover(
            &module,
            &exchange,
            &cache,
            &instruments,
            rollover + DurationNanos::new(2),
        )
        .is_empty()
    );
}

#[rstest]
fn test_fx_rollover_catches_up_each_economic_day_in_order(audusd_sim: CurrencyPair) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let mut raw_cache = Cache::default();
    add_fx_position(
        &mut raw_cache,
        &instrument,
        "T-ROLLOVER-CROSS-DAY",
        "100000",
        "1.00000",
    );
    let cache = Rc::new(RefCell::new(raw_cache));
    let exchange = get_exchange(
        Venue::new("SIM"),
        AccountType::Margin,
        BookType::L1_MBP,
        Some(cache.clone()),
    );
    exchange
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    let instruments = AHashMap::from([(instrument.id(), instrument.clone())]);

    let records = [
        ("AUS", "2024-01", dec!(1.0)),
        ("USA", "2024-01", dec!(2.0)),
        ("AUS", "2024-02", dec!(5.0)),
        ("USA", "2024-02", dec!(1.0)),
    ]
    .into_iter()
    .map(|(location, time, value)| InterestRateRecord {
        location: location.to_string(),
        time: time.to_string(),
        value,
    })
    .collect();

    let module = FXRolloverInterestModule::new(records);

    // Wednesday's rollover is not ready because the quote is absent.
    assert!(
        process_rollover(
            &module,
            &exchange,
            &cache,
            &instruments,
            rollover_timestamp(2024, 1, 31),
        )
        .is_empty()
    );

    // The quote arrives on Friday. The pending Wednesday remains first and
    // the full due batch uses each booking date's rates and multiplier.
    add_fx_quote(&exchange, &cache, instrument.id(), "0.99990", "1.00010");
    assert_eq!(
        process_rollover(
            &module,
            &exchange,
            &cache,
            &instruments,
            rollover_timestamp(2024, 2, 2),
        ),
        vec![
            rollover_amount(-3000),
            rollover_amount(4000),
            rollover_amount(12000),
        ]
    );

    // Acknowledgement advances the cursor to Friday, the stored batch end date.
    assert!(
        process_rollover(
            &module,
            &exchange,
            &cache,
            &instruments,
            rollover_timestamp(2024, 2, 2) + DurationNanos::new(1),
        )
        .is_empty()
    );
}

#[rstest]
fn test_fx_rollover_friday_to_monday_gap_books_monday_once(audusd_sim: CurrencyPair) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let mut raw_cache = Cache::default();
    add_fx_position(
        &mut raw_cache,
        &instrument,
        "T-ROLLOVER-WEEKEND",
        "100000",
        "1.00000",
    );
    let cache = Rc::new(RefCell::new(raw_cache));
    let exchange = get_exchange(
        Venue::new("SIM"),
        AccountType::Margin,
        BookType::L1_MBP,
        Some(cache.clone()),
    );
    exchange
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    add_fx_quote(&exchange, &cache, instrument.id(), "0.99990", "1.00010");
    let instruments = AHashMap::from([(instrument.id(), instrument)]);
    let module = FXRolloverInterestModule::new(rollover_records());

    assert_eq!(
        process_rollover(
            &module,
            &exchange,
            &cache,
            &instruments,
            rollover_timestamp(2020, 1, 17),
        ),
        vec![rollover_amount(-2250)]
    );
    let monday = rollover_timestamp(2020, 1, 20);
    assert_eq!(
        process_rollover(&module, &exchange, &cache, &instruments, monday),
        vec![rollover_amount(-750)]
    );
    assert!(
        process_rollover(
            &module,
            &exchange,
            &cache,
            &instruments,
            monday + DurationNanos::new(1),
        )
        .is_empty()
    );
}

#[rstest]
fn test_missing_xrate_retries_emit_one_module_warning_and_no_cache_errors(
    audusd_sim: CurrencyPair,
) {
    let log_capture = start_log_capture();

    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let mut raw_cache = Cache::default();
    add_fx_position(
        &mut raw_cache,
        &instrument,
        "T-ROLLOVER-XRATE",
        "100000",
        "1.00000",
    );
    let cache = Rc::new(RefCell::new(raw_cache));
    let exchange = get_exchange(
        Venue::new("SIM"),
        AccountType::Margin,
        BookType::L1_MBP,
        Some(cache.clone()),
    );
    exchange
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    let quote = QuoteTick::new(
        instrument.id(),
        Price::from("0.99990"),
        Price::from("1.00010"),
        Quantity::from("1000000"),
        Quantity::from("1000000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );

    exchange.borrow_mut().process_quote_tick(&quote).unwrap();
    let instruments = AHashMap::from([(instrument.id(), instrument)]);
    let module = FXRolloverInterestModule::new(rollover_records());
    let ts_now = rollover_timestamp(2020, 1, 15);

    for _ in 0..2 {
        let exchange = exchange.borrow();
        let cache = cache.borrow();

        let ctx = ExchangeContext {
            venue: Venue::new("SIM"),
            base_currency: Some(Currency::GBP()),
            instruments: &instruments,
            matching_engines: exchange.get_matching_engines(),
            cache: &cache,
        };

        assert_eq!(
            module.process(ts_now, &ctx).unwrap(),
            SimulationModuleResult::NotReady
        );
    }

    let messages = log_capture.messages();
    assert_eq!(
        messages
            .iter()
            .filter(|(level, message)| {
                *level == Level::Warn
                    && message.contains(
                        "Cannot calculate rollover for AUD/USD.SIM: exchange rate from USD to GBP",
                    )
            })
            .count(),
        1,
        "captured messages: {messages:?}"
    );
    assert!(
        messages
            .iter()
            .all(|(_, message)| !message.contains("Failed to calculate xrate"))
    );
}

#[rstest]
fn test_missing_rates_skip_instrument_and_do_not_stall_later_days(
    audusd_sim: CurrencyPair,
    gbpusd_sim: CurrencyPair,
) {
    let log_capture = start_log_capture();

    let supported = InstrumentAny::CurrencyPair(audusd_sim);
    let missing_rates = InstrumentAny::CurrencyPair(gbpusd_sim);
    let mut raw_cache = Cache::default();
    add_fx_position(
        &mut raw_cache,
        &supported,
        "T-ROLLOVER-SUPPORTED",
        "100000",
        "1.00000",
    );
    add_fx_position(
        &mut raw_cache,
        &missing_rates,
        "T-ROLLOVER-MISSING-RATES",
        "100000",
        "1.20000",
    );
    let cache = Rc::new(RefCell::new(raw_cache));
    let exchange = get_exchange(
        Venue::new("SIM"),
        AccountType::Margin,
        BookType::L1_MBP,
        Some(cache.clone()),
    );
    exchange
        .borrow_mut()
        .add_instrument(supported.clone())
        .unwrap();
    exchange
        .borrow_mut()
        .add_instrument(missing_rates.clone())
        .unwrap();
    // Deliberately no quote for `missing_rates`: the permanently missing rate
    // must skip the instrument before the transient no-price check can retry
    // the whole day.
    add_fx_quote(&exchange, &cache, supported.id(), "0.99990", "1.00010");
    let instruments = AHashMap::from([
        (supported.id(), supported.clone()),
        (missing_rates.id(), missing_rates.clone()),
    ]);
    let records = rollover_records()
        .into_iter()
        .filter(|record| record.location != "GBR")
        .collect();
    let module = FXRolloverInterestModule::new(records);
    let first_day = rollover_timestamp(2020, 1, 15);

    assert_eq!(
        process_rollover(&module, &exchange, &cache, &instruments, first_day),
        vec![rollover_amount(-2250)]
    );

    let only_missing = AHashMap::from([(missing_rates.id(), missing_rates)]);
    let exchange_ref = exchange.borrow();
    let cache_ref = cache.borrow();

    let ctx = ExchangeContext {
        venue: Venue::new("SIM"),
        base_currency: None,
        instruments: &only_missing,
        matching_engines: exchange_ref.get_matching_engines(),
        cache: &cache_ref,
    };

    assert_eq!(
        module
            .process(rollover_timestamp(2020, 1, 16), &ctx)
            .unwrap(),
        SimulationModuleResult::Completed(Vec::new())
    );
    module.acknowledge(&[]).unwrap();
    assert_eq!(
        module
            .process(rollover_timestamp(2020, 1, 17), &ctx)
            .unwrap(),
        SimulationModuleResult::Completed(Vec::new())
    );

    let messages = log_capture.messages();
    assert_eq!(
        messages
            .iter()
            .filter(|(level, message)| {
                *level == Level::Warn
                    && message.contains("Skipping rollover for GBP/USD.SIM on 2020-01-15")
            })
            .count(),
        1,
        "captured messages: {messages:?}"
    );
}

#[rstest]
fn test_unrepresentable_money_warns_once_without_error_across_recalculation(
    audusd_sim: CurrencyPair,
    gbpusd_sim: CurrencyPair,
) {
    let log_capture = start_log_capture();

    let unrepresentable = InstrumentAny::CurrencyPair(audusd_sim);
    let transient = InstrumentAny::CurrencyPair(gbpusd_sim);
    let mut raw_cache = Cache::default();
    add_fx_position(
        &mut raw_cache,
        &unrepresentable,
        "T-ROLLOVER-MONEY",
        "100000",
        "1.00000",
    );
    add_fx_position(
        &mut raw_cache,
        &transient,
        "T-ROLLOVER-MONEY-RETRY",
        "100000",
        "1.20000",
    );
    let cache = Rc::new(RefCell::new(raw_cache));
    let exchange = get_exchange(
        Venue::new("SIM"),
        AccountType::Margin,
        BookType::L1_MBP,
        Some(cache.clone()),
    );
    exchange
        .borrow_mut()
        .add_instrument(unrepresentable.clone())
        .unwrap();
    exchange
        .borrow_mut()
        .add_instrument(transient.clone())
        .unwrap();
    add_fx_quote(
        &exchange,
        &cache,
        unrepresentable.id(),
        "0.99990",
        "1.00010",
    );
    let instruments = AHashMap::from([
        (unrepresentable.id(), unrepresentable.clone()),
        (transient.id(), transient.clone()),
    ]);
    let records = vec![
        InterestRateRecord {
            location: "AUS".to_string(),
            time: "2020-01".to_string(),
            value: Decimal::MAX,
        },
        InterestRateRecord {
            location: "GBR".to_string(),
            time: "2020-01".to_string(),
            value: dec!(0.5),
        },
        InterestRateRecord {
            location: "USA".to_string(),
            time: "2020-01".to_string(),
            value: dec!(1.5),
        },
    ];
    let module = FXRolloverInterestModule::new(records);
    let rollover = rollover_timestamp(2020, 1, 15);

    assert!(process_rollover(&module, &exchange, &cache, &instruments, rollover).is_empty());
    add_fx_quote(&exchange, &cache, transient.id(), "1.19990", "1.20010");
    assert_eq!(
        process_rollover(
            &module,
            &exchange,
            &cache,
            &instruments,
            rollover + DurationNanos::new(1),
        ),
        vec![rollover_amount(-3600)]
    );

    let messages = log_capture.messages();
    assert_eq!(
        messages
            .iter()
            .filter(|(level, message)| {
                *level == Level::Warn
                    && message.contains("Skipping rollover for AUD/USD.SIM on 2020-01-15")
            })
            .count(),
        1,
        "captured messages: {messages:?}"
    );
    assert!(messages.iter().all(|(level, message)| {
        *level != Level::Error
            || !(message.contains("Skipping rollover for AUD/USD.SIM")
                && message.contains("invalid adjustment"))
    }));
}

#[rstest]
fn test_fx_rollover_is_atomic_across_instruments(
    audusd_sim: CurrencyPair,
    gbpusd_sim: CurrencyPair,
) {
    let first = InstrumentAny::CurrencyPair(audusd_sim);
    let second = InstrumentAny::CurrencyPair(gbpusd_sim);
    let mut raw_cache = Cache::default();
    add_fx_position(
        &mut raw_cache,
        &first,
        "T-ROLLOVER-ATOMIC-1",
        "100000",
        "1.00000",
    );
    add_fx_position(
        &mut raw_cache,
        &second,
        "T-ROLLOVER-ATOMIC-2",
        "100000",
        "1.20000",
    );
    let cache = Rc::new(RefCell::new(raw_cache));
    let exchange = get_exchange(
        Venue::new("SIM"),
        AccountType::Margin,
        BookType::L1_MBP,
        Some(cache.clone()),
    );
    exchange.borrow_mut().add_instrument(first.clone()).unwrap();
    exchange
        .borrow_mut()
        .add_instrument(second.clone())
        .unwrap();
    let instruments = AHashMap::from([(first.id(), first.clone()), (second.id(), second.clone())]);
    let module = FXRolloverInterestModule::new(rollover_records());
    let rollover = rollover_timestamp(2020, 1, 15);

    add_fx_quote(&exchange, &cache, first.id(), "0.99990", "1.00010");
    assert!(process_rollover(&module, &exchange, &cache, &instruments, rollover).is_empty());

    add_fx_quote(&exchange, &cache, second.id(), "1.19990", "1.20010");
    assert_eq!(
        process_rollover(
            &module,
            &exchange,
            &cache,
            &instruments,
            rollover + DurationNanos::new(1),
        )
        .len(),
        2
    );
}

#[rstest]
fn test_fx_rollover_distinguishes_same_ordinal_across_years(audusd_sim: CurrencyPair) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let mut raw_cache = Cache::default();
    add_fx_position(
        &mut raw_cache,
        &instrument,
        "T-ROLLOVER-CROSS-YEAR",
        "100000",
        "1.00000",
    );
    let cache = Rc::new(RefCell::new(raw_cache));
    let exchange = get_exchange(
        Venue::new("SIM"),
        AccountType::Margin,
        BookType::L1_MBP,
        Some(cache.clone()),
    );
    exchange
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    add_fx_quote(&exchange, &cache, instrument.id(), "0.99990", "1.00010");
    let instruments = AHashMap::from([(instrument.id(), instrument)]);
    let module = FXRolloverInterestModule::new(rollover_records());

    assert_eq!(
        process_rollover(
            &module,
            &exchange,
            &cache,
            &instruments,
            rollover_timestamp(2020, 1, 15),
        )
        .len(),
        1
    );
    // The catch-up includes the remaining 12 January 2020 weekdays and the
    // first 11 January 2021 weekdays. Dates without configured rates skip.
    assert_eq!(
        process_rollover(
            &module,
            &exchange,
            &cache,
            &instruments,
            rollover_timestamp(2021, 1, 15),
        )
        .len(),
        23
    );
}

#[rstest]
fn test_module_lifecycle_hooks(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let counts = MockModuleCounts::new();
    let exchange = get_exchange_with_module(Venue::new("BINANCE"), counts.clone());
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    let quote = QuoteTick::new(
        crypto_perpetual_ethusdt.id,
        Price::from("1000.00"),
        Price::from("1001.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );

    exchange.borrow_mut().process_quote_tick(&quote).unwrap();
    assert_eq!(counts.pre_process.get(), 1);
    assert_eq!(counts.process.get(), 0);

    exchange.borrow_mut().process_quote_tick(&quote).unwrap();
    // process() drains commands without running modules
    exchange.borrow_mut().process(UnixNanos::from(100));
    assert_eq!(counts.pre_process.get(), 2);
    assert_eq!(counts.process.get(), 0);

    exchange
        .borrow_mut()
        .process_modules(UnixNanos::from(100))
        .unwrap();
    assert_eq!(counts.process.get(), 1);

    exchange.borrow().log_diagnostics().unwrap();
    assert_eq!(counts.log_diagnostics.get(), 1);

    pre_populate_margin_account(
        &mut exchange.borrow().cache().borrow_mut(),
        AccountId::test_default().as_str(),
    );
    exchange.borrow_mut().reset().unwrap();
    assert_eq!(counts.reset.get(), 1);
}

#[rstest]
fn test_fx_rollover_logs_totals_in_currency_code_order() {
    let log_capture = start_log_capture_with_level(LevelFilter::Info);

    let pairs = [
        ("AUD/USD", "T-ROLL-USD", "1.00000"),
        ("USD/JPY", "T-ROLL-JPY", "100.000"),
        ("USD/CAD", "T-ROLL-CAD", "1.00000"),
        ("EUR/AUD", "T-ROLL-AUD", "1.00000"),
    ];

    let mut raw_cache = Cache::default();
    let mut instruments = AHashMap::new();
    let venue = Venue::new("SIM");

    for (symbol, trade_id, price) in pairs {
        let instrument =
            InstrumentAny::CurrencyPair(default_fx_ccy(Symbol::from(symbol), Some(venue)));
        add_fx_position(&mut raw_cache, &instrument, trade_id, "100000", price);
        instruments.insert(instrument.id(), instrument);
    }

    let cache = Rc::new(RefCell::new(raw_cache));
    let exchange = get_exchange(
        venue,
        AccountType::Margin,
        BookType::L1_MBP,
        Some(cache.clone()),
    );

    for (symbol, _, price) in pairs {
        let instrument_id = InstrumentId::new(Symbol::from(symbol), venue);
        exchange
            .borrow_mut()
            .add_instrument(instruments[&instrument_id].clone())
            .unwrap();
        add_fx_quote(&exchange, &cache, instrument_id, price, price);
    }

    let records = [
        ("AUS", dec!(0.75)),
        ("CAN", dec!(1.75)),
        ("EA19", dec!(-0.50)),
        ("JPN", dec!(-0.10)),
        ("USA", dec!(1.50)),
    ]
    .into_iter()
    .map(|(location, value)| InterestRateRecord {
        location: location.to_string(),
        time: "2020-01".to_string(),
        value,
    })
    .collect();

    let module = FXRolloverInterestModule::new(records);

    let applied_ts = rollover_timestamp(2020, 1, 13);
    let applied_adjustments =
        process_rollover(&module, &exchange, &cache, &instruments, applied_ts);
    assert_eq!(applied_adjustments.len(), 4);

    let unapplied_ts = rollover_timestamp(2020, 1, 14);

    let unapplied_adjustments = {
        let exchange = exchange.borrow();
        let cache = cache.borrow();

        let ctx = ExchangeContext {
            venue,
            base_currency: None,
            instruments: &instruments,
            matching_engines: exchange.get_matching_engines(),
            cache: &cache,
        };

        match module.process(unapplied_ts, &ctx).unwrap() {
            SimulationModuleResult::Completed(adjustments) => adjustments,
            SimulationModuleResult::NotReady => panic!("expected rollover adjustments"),
        }
    };

    assert_eq!(unapplied_adjustments.len(), 4);

    let outcomes: Vec<_> = unapplied_adjustments
        .iter()
        .map(|amount| {
            AccountAdjustmentOutcome::Failed(AccountAdjustmentError::MissingBalance(
                amount.currency,
            ))
        })
        .collect();

    module.acknowledge(&outcomes).unwrap();

    module.log_diagnostics().unwrap();

    let expected_totals =
        "Rollover interest (totals): -3.42 AUD, -0.68 CAD, 438 JPY, -2.05 USD".to_string();
    let expected_unapplied =
        "Rollover interest (unapplied totals): -3.42 AUD, -0.68 CAD, 438 JPY, -2.05 USD"
            .to_string();

    let info_messages: Vec<_> = log_capture
        .messages()
        .into_iter()
        .filter(|(level, _)| *level == Level::Info)
        .map(|(_, message)| message)
        .collect();

    assert!(
        info_messages.contains(&expected_totals),
        "expected {expected_totals:?} in {info_messages:?}"
    );
    assert!(
        info_messages.contains(&expected_unapplied),
        "expected {expected_unapplied:?} in {info_messages:?}"
    );
}
