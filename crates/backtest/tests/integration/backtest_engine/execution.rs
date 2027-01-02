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
    process::Command,
    rc::Rc,
};

use log::LevelFilter;
use nautilus_backtest::{
    config::{BacktestEngineConfig, SimulatedVenueConfig},
    engine::BacktestEngine,
    result::CanonicalBacktestResult,
};
use nautilus_common::{
    actor::{
        DataActor, DataActorNative,
        registry::{ActorAccessError, ActorEntry},
    },
    component::Component,
    enums::ComponentState,
    logging::{config::LoggerConfig, logging_shutdown, writer::FileWriterConfig},
    messages::execution::{SubmitOrder, TradingCommand},
    signal::Signal,
    timer::TimeEventCallback,
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos};
use nautilus_execution::{
    engine::ExecutionEngine,
    models::{
        fee::{FeeModelAny, FixedFeeModel, MakerTakerFeeModel},
        latency::{LatencyModelHandle, StaticLatencyModel},
    },
};
use nautilus_model::{
    data::{Data, MarkPriceUpdate, QuoteTick, TradeTick},
    enums::{
        AccountType, BookType, ContingencyType, LiquiditySide, OmsType, OrderSide, OrderStatus,
        OrderType, TrailingOffsetType, TriggerType,
    },
    events::{
        OrderAccepted, OrderEventAny, OrderEventType, OrderFilled, OrderInitialized,
        OrderModifyRejected, OrderRejected, OrderSubmitted, OrderTriggered, OrderUpdated,
        PositionOpened,
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, PositionId, StrategyId,
        Venue,
    },
    instruments::{
        CryptoPerpetual, Instrument, InstrumentAny,
        stubs::{audusd_sim, betting, crypto_perpetual_ethusdt},
    },
    orders::{Order, OrderAny, OrderTestBuilder},
    types::{Currency, Money, Price, Quantity},
};
use nautilus_trading::{
    Strategy, StrategyConfig, StrategyCore, TwapAlgorithm, TwapAlgorithmConfig, nautilus_strategy,
};
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use tempfile::TempDir;
use ustr::Ustr;

use super::*;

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
                "backtest_engine::execution::test_stop_limit_trigger_emits_no_invalid_state_transition_warning",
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

// Submits a bracket whose post-only entry crosses, then starts a market exit
#[derive(Debug)]
struct RejectedEntryExitStrategy {
    core: StrategyCore,
    instrument_id: InstrumentId,
    quote_count: usize,
    exits: Rc<Cell<usize>>,
}

impl DataActor for RejectedEntryExitStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        self.quote_count += 1;

        match self.quote_count {
            1 => {
                let instrument_id = self.instrument_id;
                let orders = self
                    .order()
                    .bracket()
                    .instrument_id(instrument_id)
                    .order_side(OrderSide::Buy)
                    .quantity(Quantity::from("1.000"))
                    .entry_order_type(OrderType::Limit)
                    .entry_price(Price::from("1001.00"))
                    .entry_post_only(true)
                    .tp_price(Price::from("1100.00"))
                    .sl_trigger_price(Price::from("800.00"))
                    .call();
                self.submit_order_list(orders, None, None, None)
            }
            2 => self.market_exit(),
            _ => Ok(()),
        }
    }
}

nautilus_strategy!(RejectedEntryExitStrategy, {
    fn post_market_exit(&mut self) {
        self.exits.set(self.exits.get() + 1);
    }
});

#[rstest]
fn test_rejected_oto_parent_rejects_children_and_market_exit_completes(
    #[values(false, true)] use_message_queue: bool,
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let mut engine = create_engine_with_message_queue(&crypto_perpetual_ethusdt, use_message_queue);
    let instrument_id = crypto_perpetual_ethusdt.id;
    let exits = Rc::new(Cell::new(0));
    engine
        .add_strategy(RejectedEntryExitStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("REJECTED-ENTRY-001")),
                ..Default::default()
            }),
            instrument_id,
            quote_count: 0,
            exits: Rc::clone(&exits),
        })
        .unwrap();

    let quotes = [1, 2, 3]
        .into_iter()
        .map(|secs: u64| {
            let ts = UnixNanos::from(secs * 1_000_000_000);
            Data::Quote(QuoteTick::new(
                instrument_id,
                Price::from("1000.00"),
                Price::from("1001.00"),
                Quantity::from("1.000"),
                Quantity::from("1.000"),
                ts,
                ts,
            ))
        })
        .collect();

    engine.add_data(quotes, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let orders = cache.orders(None, Some(&instrument_id), None, None, None);
    assert_eq!(orders.len(), 3);

    for order in &orders {
        assert_eq!(
            order.status(),
            OrderStatus::Rejected,
            "unexpected events {:?}",
            order.events()
        );
    }

    assert_eq!(exits.get(), 1);
}

// Submits a bracket whose market entry is larger than the top-of-book size
#[derive(Debug)]
struct MultiStepEntryStrategy {
    core: StrategyCore,
    instrument_id: InstrumentId,
    submitted: bool,
}

impl DataActor for MultiStepEntryStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        Ok(())
    }

    fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
        if self.submitted {
            return Ok(());
        }

        self.submitted = true;
        let orders = self
            .order()
            .bracket()
            .instrument_id(self.instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("2.000"))
            .tp_price(Price::from("1100.00"))
            .sl_trigger_price(Price::from("800.00"))
            .call();
        self.submit_order_list(orders, None, None, None)
    }
}

nautilus_strategy!(MultiStepEntryStrategy);

#[rstest]
fn test_full_trigger_market_entry_filling_in_steps_releases_children(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let instrument_id = crypto_perpetual_ethusdt.id;
    let venue_config = SimulatedVenueConfig::builder()
        .venue(instrument_id.venue)
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .oto_full_trigger(true)
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();
    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt))
        .unwrap();
    engine
        .add_strategy(MultiStepEntryStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("MULTI-STEP-001")),
                ..Default::default()
            }),
            instrument_id,
            submitted: false,
        })
        .unwrap();

    let quotes = [1, 2]
        .into_iter()
        .map(|secs: u64| {
            let ts = UnixNanos::from(secs * 1_000_000_000);
            Data::Quote(QuoteTick::new(
                instrument_id,
                Price::from("1000.00"),
                Price::from("1001.00"),
                Quantity::from("1.000"),
                Quantity::from("1.000"),
                ts,
                ts,
            ))
        })
        .collect();

    engine.add_data(quotes, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let orders = cache.orders(None, Some(&instrument_id), None, None, None);
    assert_eq!(orders.len(), 3);

    for order in &orders {
        let fill_count = order
            .events()
            .iter()
            .filter(|event| matches!(event, OrderEventAny::Filled(_)))
            .count();

        let expected = if order.parent_order_id().is_none() {
            assert!(fill_count > 1, "entry filled in {fill_count} step(s)");
            OrderStatus::Filled
        } else {
            OrderStatus::Accepted
        };

        assert_eq!(
            order.status(),
            expected,
            "unexpected events {:?}",
            order.events()
        );
    }
}

#[rstest]
fn test_add_strategy_registers_configured_hedging_oms_type() {
    let mut engine = create_engine();
    let instrument = crypto_perpetual_ethusdt();
    let strategy_id = StrategyId::from("FUNDING_ARBITRAGE-001");

    engine
        .add_instrument(&InstrumentAny::CryptoPerpetual(instrument.clone()))
        .unwrap();
    engine
        .add_strategy(TestStrategy::new(StrategyConfig {
            strategy_id: Some(strategy_id),
            oms_type: Some(OmsType::Hedging),
            ..Default::default()
        }))
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(engine.trader_id())
        .strategy_id(strategy_id)
        .instrument_id(instrument.id())
        .quantity(Quantity::from("1.000"))
        .build();
    let position_id = PositionId::new("CUSTOM-POSITION-001");

    engine
        .kernel()
        .exec_engine
        .borrow()
        .cache()
        .borrow_mut()
        .add_order(
            order.clone(),
            Some(position_id),
            Some(ClientId::from("BINANCE")),
            true,
        )
        .unwrap();

    let submit_order = SubmitOrder::new(
        order.trader_id(),
        Some(ClientId::from("BINANCE")),
        strategy_id,
        instrument.id(),
        order.client_order_id(),
        order.init_event().clone(),
        order.exec_algorithm_id(),
        Some(position_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    engine
        .kernel()
        .exec_engine
        .borrow()
        .execute(TradingCommand::SubmitOrder(submit_order));

    let exec_engine = engine.kernel().exec_engine.borrow();
    let cache = exec_engine.cache().borrow();
    let cached_order = cache
        .order(&order.client_order_id())
        .expect("Order should be cached");

    assert_eq!(cached_order.status(), OrderStatus::Initialized);
}

struct PostOnlyStopLimitRejectProbe {
    core: StrategyCore,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    triggered_events: Rc<RefCell<Vec<u64>>>,
    rejected_events: Rc<RefCell<Vec<u64>>>,
    order_event_log: Rc<RefCell<Vec<(OrderEventType, u64)>>>,
}

nautilus_strategy!(PostOnlyStopLimitRejectProbe, {
    fn on_order_triggered(&mut self, event: OrderTriggered) {
        self.triggered_events
            .borrow_mut()
            .push(event.ts_event.as_u64());
    }

    fn on_order_rejected(&mut self, event: OrderRejected) {
        self.rejected_events
            .borrow_mut()
            .push(event.ts_event.as_u64());
    }

    fn on_order_event(&mut self, event: OrderEventAny) {
        self.order_event_log
            .borrow_mut()
            .push((event.event_type(), event.ts_event().as_u64()));
    }
});

impl Debug for PostOnlyStopLimitRejectProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(PostOnlyStopLimitRejectProbe))
            .finish()
    }
}

impl DataActor for PostOnlyStopLimitRejectProbe {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        let base = 1_735_689_600_000_000_000_u64;
        self.clock()
            .set_time_alert_ns("submit", UnixNanos::from(base + 10), None, None)?;
        self.clock()
            .set_time_alert_ns("accept", UnixNanos::from(base + 14), None, None)?;
        Ok(())
    }

    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
        if event.name.as_str() == "submit" {
            let order = self
                .order()
                .stop_limit()
                .instrument_id(self.instrument_id)
                .order_side(OrderSide::Sell)
                .quantity(Quantity::from("3.000"))
                .price(Price::from("96.00"))
                .trigger_price(Price::from("98.00"))
                .trigger_type(TriggerType::BidAsk)
                .post_only(true)
                .client_order_id(self.client_order_id)
                .call();
            self.submit_order(order, None, None, None)?;
        }

        Ok(())
    }
}

#[rstest]
fn test_backtest_post_only_stop_limit_delivers_trigger_and_reject(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let base = 1_735_689_600_000_000_000_u64;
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
                .starting_balances(vec![Money::from("100_000 USDT")])
                .use_message_queue(true)
                .fee_model(
                    FeeModelAny::Fixed(FixedFeeModel::new(Money::from("0 USDT"), None).unwrap())
                        .into(),
                )
                .build()
                .unwrap(),
        )
        .unwrap();
    engine.add_instrument(&instrument).unwrap();

    let client_order_id = ClientOrderId::from("O-STOP-LIMIT-POST-ONLY");
    let triggered_events = Rc::new(RefCell::new(Vec::new()));
    let rejected_events = Rc::new(RefCell::new(Vec::new()));
    let order_event_log = Rc::new(RefCell::new(Vec::new()));
    engine
        .add_strategy(PostOnlyStopLimitRejectProbe {
            core: StrategyCore::new(StrategyConfig::default()),
            instrument_id,
            client_order_id,
            triggered_events: triggered_events.clone(),
            rejected_events: rejected_events.clone(),
            order_event_log: order_event_log.clone(),
        })
        .unwrap();

    let quotes = vec![
        Data::Quote(QuoteTick::new(
            instrument_id,
            Price::from("100.00"),
            Price::from("101.00"),
            Quantity::from("3.000"),
            Quantity::from("3.000"),
            (base + 1).into(),
            (base + 1).into(),
        )),
        Data::Quote(QuoteTick::new(
            instrument_id,
            Price::from("97.00"),
            Price::from("101.00"),
            Quantity::from("3.000"),
            Quantity::from("3.000"),
            (base + 28).into(),
            (base + 28).into(),
        )),
    ];
    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    assert_eq!(*triggered_events.borrow(), vec![base + 28]);
    assert_eq!(*rejected_events.borrow(), vec![base + 28]);

    let event_log = order_event_log.borrow();
    let trigger_idx = event_log
        .iter()
        .position(|(ty, _)| *ty == OrderEventType::Triggered)
        .expect("on_order_event must receive OrderTriggered");
    let reject_idx = event_log
        .iter()
        .position(|(ty, _)| *ty == OrderEventType::Rejected)
        .expect("on_order_event must receive OrderRejected");
    assert!(trigger_idx < reject_idx);

    let cache = engine.kernel().cache.borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.status(), OrderStatus::Rejected);
    assert_eq!(order.is_triggered(), Some(true));
}

struct ContingentPostOnlyStopLimitProbe {
    core: StrategyCore,
    instrument_id: InstrumentId,
    stop_id: ClientOrderId,
    limit_id: ClientOrderId,
    contingency: ContingencyType,
    reciprocal: bool,
    rejected_reasons: Rc<RefCell<Vec<(ClientOrderId, Ustr)>>>,
}

nautilus_strategy!(ContingentPostOnlyStopLimitProbe, {
    fn on_order_rejected(&mut self, event: OrderRejected) {
        self.rejected_reasons
            .borrow_mut()
            .push((event.client_order_id, event.reason));
    }
});

impl Debug for ContingentPostOnlyStopLimitProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(ContingentPostOnlyStopLimitProbe))
            .finish()
    }
}

impl DataActor for ContingentPostOnlyStopLimitProbe {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        let base = 1_735_689_600_000_000_000_u64;
        self.clock()
            .set_time_alert_ns("submit", UnixNanos::from(base + 10), None, None)?;
        Ok(())
    }

    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
        if event.name.as_str() == "submit" {
            let trader_id = self.trader_id().expect("strategy must have trader_id");
            let strategy_id = self.strategy_id().expect("strategy must have strategy_id");
            let mut stop_builder = OrderTestBuilder::new(OrderType::StopLimit);
            stop_builder
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(self.instrument_id)
                .client_order_id(self.stop_id)
                .side(OrderSide::Sell)
                .trigger_type(TriggerType::BidAsk)
                .trigger_price(Price::from("101.00"))
                .price(Price::from("96.00"))
                .quantity(Quantity::from("1.000"))
                .post_only(true)
                .ts_init(event.ts_event)
                .submit(false);

            if self.reciprocal {
                stop_builder
                    .contingency_type(self.contingency)
                    .linked_order_ids(vec![self.limit_id]);
            }

            let stop_order = stop_builder.build();
            let limit_order = OrderTestBuilder::new(OrderType::Limit)
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(self.instrument_id)
                .client_order_id(self.limit_id)
                .side(OrderSide::Sell)
                .price(Price::from("110.00"))
                .quantity(Quantity::from("1.000"))
                .contingency_type(self.contingency)
                .linked_order_ids(vec![self.stop_id])
                .ts_init(event.ts_event)
                .submit(false)
                .build();
            self.submit_order_list(vec![stop_order, limit_order], None, None, None)?;
        }

        Ok(())
    }
}

#[rstest]
#[case::oco_reciprocal(ContingencyType::Oco, true)]
#[case::ouo_reciprocal(ContingencyType::Ouo, true)]
#[case::oco_one_way(ContingencyType::Oco, false)]
#[case::ouo_one_way(ContingencyType::Ouo, false)]
fn test_backtest_deferred_post_only_stop_limit_rejects_linked_contingent_leg(
    #[case] contingency: ContingencyType,
    #[case] reciprocal: bool,
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let base = 1_735_689_600_000_000_000_u64;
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
                .starting_balances(vec![Money::from("100_000 USDT")])
                .use_message_queue(false)
                .reject_stop_orders(false)
                .support_contingent_orders(true)
                .fee_model(
                    FeeModelAny::Fixed(FixedFeeModel::new(Money::from("0 USDT"), None).unwrap())
                        .into(),
                )
                .build()
                .unwrap(),
        )
        .unwrap();
    engine.add_instrument(&instrument).unwrap();

    let stop_id = ClientOrderId::from("O-CONTINGENT-STOP-PO");
    let limit_id = ClientOrderId::from("O-CONTINGENT-LIMIT");
    let rejected_reasons = Rc::new(RefCell::new(Vec::new()));
    engine
        .add_strategy(ContingentPostOnlyStopLimitProbe {
            core: StrategyCore::new(StrategyConfig::default()),
            instrument_id,
            stop_id,
            limit_id,
            contingency,
            reciprocal,
            rejected_reasons: rejected_reasons.clone(),
        })
        .unwrap();

    let quotes = vec![
        Data::Quote(QuoteTick::new(
            instrument_id,
            Price::from("100.00"),
            Price::from("101.00"),
            Quantity::from("3.000"),
            Quantity::from("3.000"),
            (base + 1).into(),
            (base + 1).into(),
        )),
        Data::Quote(QuoteTick::new(
            instrument_id,
            Price::from("100.00"),
            Price::from("101.00"),
            Quantity::from("3.000"),
            Quantity::from("3.000"),
            (base + 20).into(),
            (base + 20).into(),
        )),
    ];
    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let stop_order = cache.order(&stop_id).unwrap();
    let limit_order = cache.order(&limit_id).unwrap();
    assert_eq!(stop_order.status(), OrderStatus::Rejected);
    assert_eq!(stop_order.is_triggered(), Some(true));
    assert_eq!(limit_order.status(), OrderStatus::Rejected);

    let reasons = rejected_reasons.borrow();
    assert_eq!(reasons.len(), 2);
    assert_eq!(reasons[0].0, stop_id);
    assert!(
        reasons[0].1.as_str().starts_with("POST_ONLY"),
        "expected POST_ONLY rejection on stop leg, was {}",
        reasons[0].1
    );
    assert_eq!(reasons[1].0, limit_id);
    assert_eq!(
        reasons[1].1.as_str(),
        format!("Contingent order {stop_id} already closed")
    );
}

struct OuoRejectedStopSameQuoteFillProbe {
    core: StrategyCore,
    instrument_id: InstrumentId,
    stop_id: ClientOrderId,
    limit_fill_id: ClientOrderId,
    limit_rest_id: ClientOrderId,
}

nautilus_strategy!(OuoRejectedStopSameQuoteFillProbe);

impl Debug for OuoRejectedStopSameQuoteFillProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(OuoRejectedStopSameQuoteFillProbe))
            .finish()
    }
}

impl DataActor for OuoRejectedStopSameQuoteFillProbe {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_quotes(self.instrument_id, None, None);
        let base = 1_735_689_600_000_000_000_u64;
        self.clock()
            .set_time_alert_ns("submit", UnixNanos::from(base + 10), None, None)?;
        Ok(())
    }

    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
        if event.name.as_str() == "submit" {
            let trader_id = self.trader_id().expect("strategy must have trader_id");
            let strategy_id = self.strategy_id().expect("strategy must have strategy_id");
            let stop_order = OrderTestBuilder::new(OrderType::StopLimit)
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(self.instrument_id)
                .client_order_id(self.stop_id)
                .side(OrderSide::Buy)
                .trigger_type(TriggerType::BidAsk)
                .trigger_price(Price::from("102.00"))
                .price(Price::from("105.00"))
                .quantity(Quantity::from("1.000"))
                .post_only(true)
                .contingency_type(ContingencyType::Ouo)
                .linked_order_ids(vec![self.limit_fill_id, self.limit_rest_id])
                .ts_init(event.ts_event)
                .submit(false)
                .build();
            let limit_fill = OrderTestBuilder::new(OrderType::Limit)
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(self.instrument_id)
                .client_order_id(self.limit_fill_id)
                .side(OrderSide::Sell)
                .price(Price::from("102.00"))
                .quantity(Quantity::from("1.000"))
                .contingency_type(ContingencyType::Ouo)
                .linked_order_ids(vec![self.stop_id])
                .ts_init(event.ts_event)
                .submit(false)
                .build();
            let limit_rest = OrderTestBuilder::new(OrderType::Limit)
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(self.instrument_id)
                .client_order_id(self.limit_rest_id)
                .side(OrderSide::Sell)
                .price(Price::from("110.00"))
                .quantity(Quantity::from("1.000"))
                .ts_init(event.ts_event)
                .submit(false)
                .build();
            self.submit_order_list(vec![stop_order, limit_fill, limit_rest], None, None, None)?;
        }

        Ok(())
    }
}

#[rstest]
fn test_backtest_deferred_ouo_post_only_stop_rejection_keeps_sibling_limit_working(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let base = 1_735_689_600_000_000_000_u64;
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
                .starting_balances(vec![Money::from("100_000 USDT")])
                .use_message_queue(false)
                .reject_stop_orders(false)
                .support_contingent_orders(true)
                .fee_model(
                    FeeModelAny::Fixed(FixedFeeModel::new(Money::from("0 USDT"), None).unwrap())
                        .into(),
                )
                .build()
                .unwrap(),
        )
        .unwrap();
    engine.add_instrument(&instrument).unwrap();

    let stop_id = ClientOrderId::from("O-OUO-STOP-PO");
    let limit_fill_id = ClientOrderId::from("O-OUO-LIMIT-FILL");
    let limit_rest_id = ClientOrderId::from("O-OUO-LIMIT-REST");
    engine
        .add_strategy(OuoRejectedStopSameQuoteFillProbe {
            core: StrategyCore::new(StrategyConfig::default()),
            instrument_id,
            stop_id,
            limit_fill_id,
            limit_rest_id,
        })
        .unwrap();

    let quotes = vec![
        Data::Quote(QuoteTick::new(
            instrument_id,
            Price::from("100.00"),
            Price::from("101.00"),
            Quantity::from("3.000"),
            Quantity::from("3.000"),
            (base + 1).into(),
            (base + 1).into(),
        )),
        Data::Quote(QuoteTick::new(
            instrument_id,
            Price::from("103.00"),
            Price::from("104.00"),
            Quantity::from("3.000"),
            Quantity::from("3.000"),
            (base + 28).into(),
            (base + 28).into(),
        )),
    ];
    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let stop_order = cache.order(&stop_id).unwrap();
    let limit_fill = cache.order(&limit_fill_id).unwrap();
    let limit_rest = cache.order(&limit_rest_id).unwrap();

    assert_eq!(stop_order.status(), OrderStatus::Rejected);
    assert_eq!(stop_order.is_triggered(), Some(true));
    assert!(
        !stop_order
            .events()
            .iter()
            .any(|event| matches!(event, OrderEventAny::Canceled(_)))
    );
    assert_eq!(limit_fill.status(), OrderStatus::Filled);
    assert_eq!(limit_rest.status(), OrderStatus::Accepted);
}
