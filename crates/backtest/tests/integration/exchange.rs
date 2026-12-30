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
use log::{Level, LevelFilter, Log, Metadata, Record};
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
    messages::execution::{
        CancelAllOrders, CancelOrder, ModifyOrder, SubmitOrder, SubmitOrderList, TradingCommand,
    },
    msgbus::{
        self, MessagingSwitchboard, ShareableMessageHandler,
        stubs::{
            TypedIntoMessageSavingHandler, get_any_saving_handler,
            get_typed_into_message_saving_handler, get_typed_message_saving_handler,
        },
        typed_handler::{TypedHandler, TypedIntoHandler},
    },
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos, datetime::get_timezone};
#[cfg(feature = "defi")]
use nautilus_execution::order_manager::{OrderManagerAction, manager::OrderManager};
use nautilus_execution::{
    engine::ExecutionEngine,
    models::{
        fee::{FeeModelAny, MakerTakerFeeModel},
        latency::{LatencyModelHandle, StaticLatencyModel},
    },
};
#[cfg(feature = "defi")]
use nautilus_model::enums::CurrencyType;
use nautilus_model::{
    accounts::{Account, AccountAny, CashAccount, MarginAccount},
    data::{
        Bar, BarType, BookOrder, DEPTH_INLINE_LEN, Data, FundingRateUpdate, InstrumentStatus,
        MarkPriceUpdate, OrderBookDelta, OrderBookDeltas, QuoteTick, TradeTick,
        stubs::{stub_deltas, stub_depth, stub_depth10},
    },
    enums::{
        AccountType, AggressorSide, AssetClass, BookAction, BookType, ContingencyType,
        LiquiditySide, MarketStatus, MarketStatusAction, OmsType, OptionKind, OrderSide,
        OrderStatus, OrderType, PositionAdjustmentType,
    },
    events::{
        AccountState, FundingSettlement, OrderEventAny, OrderEventType, OrderFilled, PositionEvent,
        order::spec::OrderPendingUpdateSpec,
    },
    fees::MakerTakerFeeRates,
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, OrderListId, PositionId, StrategyId, Symbol,
        TradeId, TraderId, Venue, VenueOrderId,
    },
    instruments::{
        CryptoOption, CryptoPerpetual, CurrencyPair, Equity, Instrument, InstrumentAny,
        OptionContract,
        stubs::{
            audusd_sim, btcusd_bybit, cfd_gold, crypto_perpetual_ethusdt, default_fx_ccy,
            equity_aapl, futures_contract_es, gbpusd_sim,
        },
    },
    orders::{Order, OrderAny, OrderList, OrderTestBuilder, stubs::TestOrderEventStubs},
    position::Position,
    stubs::TestDefault,
    types::{
        AccountBalance, Currency, MarginBalance, Money, Price, Quantity,
        money::{MONEY_RAW_MAX, MoneyRaw},
        price::PRICE_UNDEF,
    },
};
#[cfg(feature = "defi")]
use nautilus_model::{
    instruments::stubs::currency_pair_btcusdt, orders::stubs::OrderFilledTestBuilder,
};
use nautilus_testkit::cache::TestCacheDatabaseControl;
use parking_lot::Mutex;
use rstest::rstest;
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use ustr::Ustr;

fn get_exchange(
    venue: Venue,
    account_type: AccountType,
    book_type: BookType,
    cache: Option<Rc<RefCell<Cache>>>,
) -> Rc<RefCell<SimulatedExchange>> {
    get_exchange_with_oms(venue, OmsType::Netting, account_type, book_type, cache)
}

fn get_exchange_with_oms(
    venue: Venue,
    oms_type: OmsType,
    account_type: AccountType,
    book_type: BookType,
    cache: Option<Rc<RefCell<Cache>>>,
) -> Rc<RefCell<SimulatedExchange>> {
    let cache = cache.unwrap_or(Rc::new(RefCell::new(Cache::default())));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let config = SimulatedVenueConfig::builder()
        .venue(venue)
        .oms_type(oms_type)
        .account_type(account_type)
        .book_type(book_type)
        .starting_balances(vec![Money::new(1000.0, Currency::USD())])
        .default_leverage(Decimal::ONE)
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    let exchange = Rc::new(RefCell::new(
        SimulatedExchange::new(config, cache.clone(), clock).unwrap(),
    ));
    SimulatedExchange::register_spread_quote_endpoint(&exchange);

    let clock = VirtualClock::new();
    let execution_client = BacktestExecutionClient::new(
        TraderId::test_default(),
        AccountId::test_default(),
        &exchange,
        cache,
        Rc::new(RefCell::new(clock)),
        None,
        None,
    );
    exchange
        .borrow_mut()
        .register_client(Rc::new(execution_client));

    exchange
}

fn create_submit_order_command(
    ts_init: UnixNanos,
    client_order_id: &str,
) -> (OrderAny, TradingCommand) {
    let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::new(client_order_id))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("1000.00"))
        .build();
    let command = TradingCommand::SubmitOrder(SubmitOrder::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        instrument_id,
        order.client_order_id(),
        order.init_event().clone(),
        None,
        None,
        None, // params
        UUID4::default(),
        ts_init,
        None, // correlation_id
        None, // causation_id
    ));
    (order, command)
}

#[rstest]
#[should_panic(
    expected = "Condition failed: 'Venue of instrument id' value of BINANCE was not equal to 'Venue of simulated exchange' value of SIM"
)]
fn test_venue_mismatch_between_exchange_and_instrument(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let exchange = get_exchange(
        Venue::new("SIM"),
        AccountType::Margin,
        BookType::L1_MBP,
        None,
    );
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    exchange.borrow_mut().add_instrument(instrument).unwrap();
}

#[rstest]
#[case::crypto_perpetual(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()))]
#[case::futures_contract(InstrumentAny::FuturesContract(futures_contract_es(None, None)))]
#[should_panic(expected = "Cash account cannot trade futures or perpetuals")]
fn test_cash_account_trading_futures_or_perpetuals(#[case] instrument: InstrumentAny) {
    let exchange = get_exchange(
        instrument.id().venue,
        AccountType::Cash,
        BookType::L1_MBP,
        None,
    );
    exchange.borrow_mut().add_instrument(instrument).unwrap();
}

#[rstest]
fn test_matching_engine_iteration_order_is_stable_across_rebuilds(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let first_instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let mut second = crypto_perpetual_ethusdt;
    second.id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    second.raw_symbol = Symbol::from("BTCUSDT");
    second.base_currency = Currency::from("BTC");
    let second_instrument = InstrumentAny::CryptoPerpetual(second);
    let expected = vec![first_instrument.id(), second_instrument.id()];

    for _ in 0..32 {
        let exchange = get_exchange(
            Venue::new("BINANCE"),
            AccountType::Margin,
            BookType::L1_MBP,
            None,
        );
        exchange
            .borrow_mut()
            .add_instrument(first_instrument.clone())
            .unwrap();
        exchange
            .borrow_mut()
            .add_instrument(second_instrument.clone())
            .unwrap();

        let actual = exchange
            .borrow()
            .get_matching_engines()
            .keys()
            .copied()
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }
}

#[rstest]
#[case(false)]
#[case(true)]
fn test_liquidation_closes_all_breached_currencies_in_one_pass(
    audusd_sim: CurrencyPair,
    #[case] reverse_balances: bool,
) {
    let usd = Currency::USD();
    let jpy = Currency::JPY();
    let audusd = InstrumentAny::CurrencyPair(audusd_sim.clone());
    let mut usdjpy = audusd_sim;
    usdjpy.id = InstrumentId::from("USD/JPY.SIM");
    usdjpy.raw_symbol = Symbol::from("USD/JPY");
    usdjpy.base_currency = usd;
    usdjpy.quote_currency = jpy;
    let usdjpy = InstrumentAny::CurrencyPair(usdjpy);
    let mut balances = vec![
        AccountBalance::new(Money::new(1.0, usd), Money::zero(usd), Money::new(1.0, usd)),
        AccountBalance::new(Money::new(1.0, jpy), Money::zero(jpy), Money::new(1.0, jpy)),
    ];

    if reverse_balances {
        balances.reverse();
    }

    let account = MarginAccount::new(
        AccountState::new(
            AccountId::from("SIM-001"),
            AccountType::Margin,
            balances.clone(),
            vec![
                MarginBalance::new(
                    Money::new(10.0, usd),
                    Money::new(10.0, usd),
                    Some(audusd.id()),
                ),
                MarginBalance::new(
                    Money::new(10.0, jpy),
                    Money::new(10.0, jpy),
                    Some(usdjpy.id()),
                ),
            ],
            false,
            UUID4::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        ),
        false,
    );
    let mut raw_cache = Cache::default();
    raw_cache.add_account(AccountAny::Margin(account)).unwrap();
    add_fx_position(
        &mut raw_cache,
        &audusd,
        "T-LIQUIDATION-USD",
        "100000",
        "2.00000",
    );
    add_fx_position(
        &mut raw_cache,
        &usdjpy,
        "T-LIQUIDATION-JPY",
        "100000",
        "200.00000",
    );
    let cache = Rc::new(RefCell::new(raw_cache));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let config = SimulatedVenueConfig::builder()
        .venue(Venue::new("SIM"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(
            balances
                .iter()
                .map(|balance| balance.total)
                .collect::<Vec<_>>(),
        )
        .default_leverage(Decimal::ONE)
        .liquidation_enabled(true)
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    let exchange = Rc::new(RefCell::new(
        SimulatedExchange::new(config, cache.clone(), clock.clone()).unwrap(),
    ));
    let client = BacktestExecutionClient::new(
        TraderId::test_default(),
        AccountId::from("SIM-001"),
        &exchange,
        cache.clone(),
        clock.clone(),
        None,
        None,
    );
    exchange.borrow_mut().register_client(Rc::new(client));
    exchange
        .borrow_mut()
        .add_instrument(audusd.clone())
        .unwrap();
    exchange
        .borrow_mut()
        .add_instrument(usdjpy.clone())
        .unwrap();
    add_fx_quote(&exchange, &cache, audusd.id(), "1.00000", "1.00010");
    add_fx_quote(&exchange, &cache, usdjpy.id(), "100.00000", "100.00010");
    let (handler, saving_handler) = get_typed_into_message_saving_handler::<OrderEventAny>(None);
    msgbus::register_order_event_endpoint(MessagingSwitchboard::exec_engine_process(), handler);

    {
        let cache = cache.borrow();
        let account = cache.account_for_venue_owned(&Venue::new("SIM")).unwrap();
        let AccountAny::Margin(account) = account else {
            panic!("expected margin account");
        };
        let currencies = account.currencies();
        assert_eq!(currencies.len(), 2, "{currencies:?}");
        assert_eq!(account.total_maintenance_margin(usd), Money::new(10.0, usd));
        assert_eq!(account.total_maintenance_margin(jpy), Money::new(10.0, jpy));
        assert_eq!(
            cache
                .positions_open(Some(&Venue::new("SIM")), None, None, None, None)
                .len(),
            2
        );

        for position in cache.positions_open(Some(&Venue::new("SIM")), None, None, None, None) {
            assert!(cache.calculate_unrealized_pnl(&position).unwrap().as_f64() < 0.0);
        }
    }

    let parent_id = ClientOrderId::from("OTO-LIQUIDATION-PARENT");
    let child_id = ClientOrderId::from("OTO-LIQUIDATION-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1"))
        .price(Price::from("0.90000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .build();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(usdjpy.id())
        .client_order_id(child_id)
        .parent_order_id(parent_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1"))
        .price(Price::from("300.00000"))
        .build();

    for order in [&parent, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::submitted(
                order,
                AccountId::from("SIM-001"),
            ))
            .unwrap();
        exchange
            .borrow_mut()
            .send(TradingCommand::SubmitOrder(SubmitOrder::from_order(
                order,
                TraderId::test_default(),
                None,
                None,
                UUID4::new(),
                2.into(),
            )));
    }

    exchange.borrow_mut().process(2.into());

    let _ = clock.borrow_mut().advance_time(UnixNanos::from(3), true);
    exchange
        .borrow_mut()
        .process_liquidations(UnixNanos::from(3))
        .unwrap();

    let mut liquidated = saving_handler
        .get_messages()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill)
                if fill.client_order_id.as_str().starts_with("LIQUIDATION-") =>
            {
                Some(fill.instrument_id)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    liquidated.sort_unstable();
    let mut expected = vec![audusd.id(), usdjpy.id()];
    expected.sort_unstable();
    assert_eq!(liquidated, expected);

    let canceled: Vec<_> = saving_handler
        .get_messages()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Canceled(cancel) if cancel.client_order_id == child_id => {
                Some((cancel.instrument_id, cancel.ts_event))
            }
            _ => None,
        })
        .collect();

    assert_eq!(canceled, vec![(usdjpy.id(), UnixNanos::from(3))]);
}

#[rstest]
#[case::quote(None, Some("0.99000"), None, None, true)]
#[case::trade(None, None, Some("0.99000"), None, true)]
#[case::bar(None, None, None, Some("0.99000"), true)]
#[case::mark_over_quote(Some("0.99000"), Some("1.00000"), None, None, true)]
#[case::mark_over_quote_no_breach(Some("1.00000"), Some("0.99000"), None, None, false)]
#[case::mark_over_trade_no_breach(Some("1.00000"), None, Some("0.99000"), None, false)]
#[case::quote_over_trade_no_breach(None, Some("1.00000"), Some("0.99000"), None, false)]
#[case::trade_over_bar_no_breach(None, None, Some("1.00000"), Some("0.99000"), false)]
fn test_liquidation_values_positions_with_price_fallback(
    audusd_sim: CurrencyPair,
    #[case] mark: Option<&str>,
    #[case] quote: Option<&str>,
    #[case] trade: Option<&str>,
    #[case] bar_close: Option<&str>,
    #[case] expected_liquidation: bool,
) {
    let audusd = InstrumentAny::CurrencyPair(audusd_sim);
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let (exchange, cache) = liquidation_fallback_exchange(&audusd, OrderSide::Buy, &clock);
    let ts = UnixNanos::from(2);

    if let Some(price) = bar_close {
        let price = Price::from(price);
        let bar = Bar::new(
            BarType::from("AUD/USD.SIM-1-MINUTE-LAST-EXTERNAL"),
            price,
            price,
            price,
            price,
            Quantity::from("1000000"),
            ts,
            ts,
        );
        cache.borrow_mut().add_bar(bar).unwrap();
        exchange.borrow_mut().process_bar(bar).unwrap();
    }

    if let Some(price) = trade {
        let trade = TradeTick::new(
            audusd.id(),
            Price::from(price),
            Quantity::from("1000000"),
            AggressorSide::Sell,
            TradeId::from("T-FALLBACK-1"),
            ts,
            ts,
        );
        cache.borrow_mut().add_trade(trade).unwrap();
        exchange.borrow_mut().process_trade_tick(&trade).unwrap();
    }

    if let Some(price) = quote {
        add_fx_quote(&exchange, &cache, audusd.id(), price, price);
    }

    if let Some(price) = mark {
        let mark = MarkPriceUpdate::new(audusd.id(), Price::from(price), ts, ts);
        cache.borrow_mut().add_mark_price(mark).unwrap();
        exchange.borrow_mut().process_mark_price(&mark).unwrap();
    }

    let liquidated = run_liquidation_check(&exchange, &clock, UnixNanos::from(3));
    assert_eq!(liquidated, expected_liquidation);
}

// Bars are (bar type, close or `None` for `PRICE_UNDEF`, `ts_event` secs, `ts_init` secs)
#[rstest]
#[case::equal_close_bid_values_long(
    OrderSide::Buy,
    &[
        ("AUD/USD.SIM-1-MINUTE-BID-EXTERNAL", Some("0.99000"), 60, 60),
        ("AUD/USD.SIM-1-MINUTE-ASK-EXTERNAL", Some("1.00000"), 60, 60),
    ],
    true,
)]
#[case::equal_close_ask_values_short(
    OrderSide::Sell,
    &[
        ("AUD/USD.SIM-1-MINUTE-BID-EXTERNAL", Some("1.00000"), 60, 60),
        ("AUD/USD.SIM-1-MINUTE-ASK-EXTERNAL", Some("1.01000"), 60, 60),
    ],
    true,
)]
#[case::open_stamped_latest_close(
    OrderSide::Buy,
    &[
        ("AUD/USD.SIM-1-MINUTE-LAST-EXTERNAL", Some("1.00000"), 3480, 3540),
        ("AUD/USD.SIM-1-HOUR-LAST-EXTERNAL", Some("0.99000"), 0, 3600),
    ],
    true,
)]
#[case::open_stamped_latest_close_no_breach(
    OrderSide::Buy,
    &[
        ("AUD/USD.SIM-1-MINUTE-LAST-EXTERNAL", Some("0.99000"), 3480, 3540),
        ("AUD/USD.SIM-1-HOUR-LAST-EXTERNAL", Some("1.00000"), 0, 3600),
    ],
    false,
)]
#[case::undefined_close_skipped(
    OrderSide::Buy,
    &[
        ("AUD/USD.SIM-1-MINUTE-LAST-EXTERNAL", Some("0.99000"), 60, 60),
        ("AUD/USD.SIM-1-SECOND-LAST-EXTERNAL", None, 61, 61),
    ],
    true,
)]
fn test_liquidation_bar_fallback_selection(
    audusd_sim: CurrencyPair,
    #[case] side: OrderSide,
    #[case] bars: &[(&str, Option<&str>, u64, u64)],
    #[case] expected_liquidation: bool,
) {
    let audusd = InstrumentAny::CurrencyPair(audusd_sim);
    let secs = |secs: u64| UnixNanos::from(secs * 1_000_000_000);
    let ts_now = bars.iter().map(|bar| secs(bar.3)).max().unwrap();

    // Each cache seeds its bar type map differently, so rebuild to cover both iteration orders
    for _ in 0..32 {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let (exchange, cache) = liquidation_fallback_exchange(&audusd, side, &clock);

        for &(bar_type, close, ts_event, ts_init) in bars {
            let close = close.map_or_else(|| Price::from_raw(PRICE_UNDEF, 0), Price::from);
            let bar = Bar::new(
                BarType::from(bar_type),
                close,
                close,
                close,
                close,
                Quantity::from("1000000"),
                secs(ts_event),
                secs(ts_init),
            );
            cache.borrow_mut().add_bar(bar).unwrap();
            exchange.borrow_mut().process_bar(bar).unwrap();
        }

        let liquidated = run_liquidation_check(&exchange, &clock, ts_now);
        assert_eq!(liquidated, expected_liquidation);
    }
}

#[rstest]
fn test_liquidation_bar_fallback_refreshes_between_checks(audusd_sim: CurrencyPair) {
    let audusd = InstrumentAny::CurrencyPair(audusd_sim);
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let (exchange, cache) = liquidation_fallback_exchange(&audusd, OrderSide::Buy, &clock);
    let mut actual = Vec::new();

    for (bar_type, value, ts) in [
        ("AUD/USD.SIM-1-MINUTE-LAST-EXTERNAL", "1.00000", 2),
        ("AUD/USD.SIM-1-SECOND-LAST-INTERNAL", "0.99000", 3),
    ] {
        let close = Price::from(value);
        let ts = UnixNanos::from(ts);

        let bar = Bar::new(
            BarType::from(bar_type),
            close,
            close,
            close,
            close,
            Quantity::from("1000000"),
            ts,
            ts,
        );
        cache.borrow_mut().add_bar(bar).unwrap();
        exchange.borrow_mut().process_bar(bar).unwrap();
        actual.push(run_liquidation_check(&exchange, &clock, ts));
    }

    assert_eq!(actual, vec![false, true]);
}

#[rstest]
#[case(-1, true)]
#[case(0, true)]
#[case(1, false)]
fn test_liquidation_at_fixed_point_threshold(
    audusd_sim: CurrencyPair,
    #[case] equity_offset: i8,
    #[case] liquidated: bool,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let (exchange, cache) = liquidation_fallback_exchange(&instrument, OrderSide::Buy, &clock);
    let currency = Currency::USD();
    let maintenance = Money::from_mantissa_exponent(1_000_000_000, 0, currency);
    let total = Money::from_raw(maintenance.raw() + MoneyRaw::from(equity_offset), currency);
    let balance = AccountBalance::new(total, Money::zero(currency), total);

    let Some(AccountAny::Margin(mut account)) = cache
        .borrow()
        .account_for_venue_owned(&instrument.id().venue)
    else {
        panic!("expected margin account");
    };

    account.base.balances.insert(currency, balance);
    account.update_margin(MarginBalance::new(
        Money::zero(currency),
        maintenance,
        Some(instrument.id()),
    ));
    cache
        .borrow_mut()
        .update_account_owned(AccountAny::Margin(account))
        .unwrap();
    add_fx_quote(&exchange, &cache, instrument.id(), "1.00000", "1.00010");

    let actual = run_liquidation_check(&exchange, &clock, UnixNanos::from(3));

    assert_eq!(actual, liquidated);
}

#[cfg(feature = "defi")]
#[rstest]
#[case(16, true)]
#[case(17, false)]
#[case(18, false)]
fn test_liquidation_checks_money_precision(
    mut audusd_sim: CurrencyPair,
    #[case] precision: u8,
    #[case] supported: bool,
    #[values("balance", "maintenance margin", "unrealized PnL")] field: &str,
) {
    let usd = Currency::USD();
    let currency = Currency::new("USD", precision, 840, "US Dollar", CurrencyType::Fiat);
    if field == "unrealized PnL" {
        audusd_sim.quote_currency = currency;
    }

    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let (exchange, cache) = liquidation_fallback_exchange(&instrument, OrderSide::Buy, &clock);
    let account = cache.borrow().account_for_venue_owned(&Venue::from("SIM"));

    let Some(AccountAny::Margin(mut account)) = account else {
        panic!("expected margin account");
    };

    let source = match field {
        "balance" => {
            let total = Money::from_decimal(1000.into(), currency).unwrap();
            let balance = AccountBalance::new(total, Money::zero(currency), total);
            account.base.balances.insert(usd, balance);
            "balance for SIM-001 (USD)".to_string()
        }
        "maintenance margin" => {
            // The margin's currency and the maintenance amount share a code, with distinct scales
            account
                .margins
                .get_mut(&instrument.id())
                .unwrap()
                .maintenance = Money::from_decimal(10.into(), currency).unwrap();
            format!("maintenance margin for {} (USD)", instrument.id())
        }
        "unrealized PnL" => {
            format!(
                "value for P-T-LIQUIDATION-FALLBACK ({}, USD)",
                instrument.id()
            )
        }
        _ => unreachable!(),
    };

    cache
        .borrow_mut()
        .update_account_owned(AccountAny::Margin(account))
        .unwrap();
    add_fx_quote(&exchange, &cache, instrument.id(), "0.99000", "0.99010");
    let saver = register_order_event_saving_handler();
    let ts = UnixNanos::from(3);
    let _ = clock.borrow_mut().advance_time(ts, true);

    let result = exchange.borrow_mut().process_liquidations(ts);
    if supported {
        result.unwrap();
        assert_eq!(saver.get_messages().iter().filter(|event| matches!(event, OrderEventAny::Filled(fill) if fill.client_order_id.as_str().starts_with("LIQUIDATION-"))).count(), 1);
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "Cannot check liquidation {source}: Fixed-point precision {precision} exceeds maximum float precision 16"
            ),
        );
        assert!(saver.get_messages().is_empty());
    }
}

// Opens 100,000 AUD/USD at 1.00000 on `side` against 1,000 USD and 10 USD maintenance margin,
// so the account is safe at 1.00000 and a 0.01000 adverse move takes equity to zero.
fn liquidation_fallback_exchange(
    audusd: &InstrumentAny,
    side: OrderSide,
    clock: &Rc<RefCell<VirtualClock>>,
) -> (Rc<RefCell<SimulatedExchange>>, Rc<RefCell<Cache>>) {
    let usd = Currency::USD();
    let balance = AccountBalance::new(
        Money::new(1_000.0, usd),
        Money::zero(usd),
        Money::new(1_000.0, usd),
    );
    let account = MarginAccount::new(
        AccountState::new(
            AccountId::from("SIM-001"),
            AccountType::Margin,
            vec![balance],
            vec![MarginBalance::new(
                Money::new(10.0, usd),
                Money::new(10.0, usd),
                Some(audusd.id()),
            )],
            false,
            UUID4::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        ),
        false,
    );
    let mut raw_cache = Cache::default();
    raw_cache.add_account(AccountAny::Margin(account)).unwrap();
    add_fx_position_with_side(
        &mut raw_cache,
        audusd,
        "T-LIQUIDATION-FALLBACK",
        side,
        "100000",
        "1.00000",
    );
    let cache = Rc::new(RefCell::new(raw_cache));
    let config = SimulatedVenueConfig::builder()
        .venue(Venue::new("SIM"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![balance.total])
        .default_leverage(Decimal::ONE)
        .liquidation_enabled(true)
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    let exchange = Rc::new(RefCell::new(
        SimulatedExchange::new(config, cache.clone(), clock.clone()).unwrap(),
    ));
    let client = BacktestExecutionClient::new(
        TraderId::test_default(),
        AccountId::from("SIM-001"),
        &exchange,
        cache.clone(),
        clock.clone(),
        None,
        None,
    );
    exchange.borrow_mut().register_client(Rc::new(client));
    exchange
        .borrow_mut()
        .add_instrument(audusd.clone())
        .unwrap();

    (exchange, cache)
}

fn run_liquidation_check(
    exchange: &Rc<RefCell<SimulatedExchange>>,
    clock: &Rc<RefCell<VirtualClock>>,
    ts_now: UnixNanos,
) -> bool {
    let saving_handler = register_order_event_saving_handler();
    let _ = clock.borrow_mut().advance_time(ts_now, true);
    exchange.borrow_mut().process_liquidations(ts_now).unwrap();

    saving_handler.get_messages().iter().any(|event| {
        matches!(
            event,
            OrderEventAny::Filled(fill) if fill.client_order_id.as_str().starts_with("LIQUIDATION-")
        )
    })
}

#[rstest]
fn test_append_only_matching_engine_raw_ids_start_at_one_and_increment(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let first_instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let mut second = crypto_perpetual_ethusdt;
    second.id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    second.raw_symbol = Symbol::from("BTCUSDT");
    second.base_currency = Currency::from("BTC");
    let second_instrument = InstrumentAny::CryptoPerpetual(second);
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L1_MBP,
        None,
    );

    exchange
        .borrow_mut()
        .add_instrument(first_instrument.clone())
        .unwrap();
    exchange
        .borrow_mut()
        .add_instrument(second_instrument.clone())
        .unwrap();

    let exchange = exchange.borrow();
    assert_eq!(
        exchange
            .get_matching_engine(&first_instrument.id())
            .unwrap()
            .raw_id,
        1
    );
    assert_eq!(
        exchange
            .get_matching_engine(&second_instrument.id())
            .unwrap()
            .raw_id,
        2
    );
}

#[rstest]
fn test_readded_instrument_does_not_collide_generated_fill_ids(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let saving_handler = register_order_event_saving_handler();
    let cache = Rc::new(RefCell::new(Cache::default()));
    let exchange = get_exchange_with_oms(
        Venue::new("BINANCE"),
        OmsType::Hedging,
        AccountType::Margin,
        BookType::L1_MBP,
        Some(cache.clone()),
    );
    let first_instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let mut second = crypto_perpetual_ethusdt;
    second.id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    second.raw_symbol = Symbol::from("BTCUSDT");
    second.base_currency = Currency::from("BTC");
    let second_instrument = InstrumentAny::CryptoPerpetual(second);

    exchange
        .borrow_mut()
        .add_instrument(first_instrument.clone())
        .unwrap();
    exchange
        .borrow_mut()
        .add_instrument(second_instrument.clone())
        .unwrap();

    let fill_timestamp = UnixNanos::from(2);
    exchange
        .borrow_mut()
        .process_quote_tick(&QuoteTick::new(
            first_instrument.id(),
            Price::from("1000.00"),
            Price::from("1001.00"),
            Quantity::from("10.000"),
            Quantity::from("10.000"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();
    let pre_readd_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(first_instrument.id())
        .client_order_id(ClientOrderId::from("O-READD-PRE"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("1001.00"))
        .build();
    submit_matching_option_limit(&exchange, &cache, &pre_readd_order, fill_timestamp);

    exchange
        .borrow_mut()
        .add_instrument(first_instrument.clone())
        .unwrap();

    for instrument in [&first_instrument, &second_instrument] {
        exchange
            .borrow_mut()
            .process_quote_tick(&QuoteTick::new(
                instrument.id(),
                Price::from("1000.00"),
                Price::from("1001.00"),
                Quantity::from("10.000"),
                Quantity::from("10.000"),
                UnixNanos::from(1),
                UnixNanos::from(1),
            ))
            .unwrap();
    }

    let first_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(first_instrument.id())
        .client_order_id(ClientOrderId::from("O-READD-FIRST"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("1001.00"))
        .build();
    let second_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(second_instrument.id())
        .client_order_id(ClientOrderId::from("O-READD-SECOND"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("1001.00"))
        .build();

    submit_matching_option_limit(&exchange, &cache, &first_order, fill_timestamp);
    submit_matching_option_limit(&exchange, &cache, &second_order, fill_timestamp);

    let messages = saving_handler.get_messages();
    let pre_readd_fill = matching_option_fill(&messages, pre_readd_order.client_order_id());
    let first_fill = matching_option_fill(&messages, first_order.client_order_id());
    let second_fill = matching_option_fill(&messages, second_order.client_order_id());
    assert_eq!(pre_readd_fill.ts_event, first_fill.ts_event);
    assert_ne!(pre_readd_fill.venue_order_id, first_fill.venue_order_id);
    assert_ne!(pre_readd_fill.trade_id, first_fill.trade_id);
    assert_eq!(first_fill.ts_event, second_fill.ts_event);
    assert_ne!(first_fill.venue_order_id, second_fill.venue_order_id);
    assert_ne!(first_fill.position_id, second_fill.position_id);
    assert_ne!(first_fill.trade_id, second_fill.trade_id);
}

#[rstest]
fn test_same_timestamp_fills_follow_matching_engine_registration_order(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let saving_handler = register_order_event_saving_handler();
    let first_instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let mut second = crypto_perpetual_ethusdt;
    second.id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    second.raw_symbol = Symbol::from("BTCUSDT");
    second.base_currency = Currency::from("BTC");
    let second_instrument = InstrumentAny::CryptoPerpetual(second);
    let instruments = [&first_instrument, &second_instrument];
    let expected = vec![first_instrument.id(), second_instrument.id()];

    for rebuild in 0..32 {
        let cache = Rc::new(RefCell::new(Cache::default()));
        let exchange = get_exchange(
            Venue::new("BINANCE"),
            AccountType::Margin,
            BookType::L1_MBP,
            Some(cache.clone()),
        );

        for (index, instrument) in instruments.iter().enumerate() {
            exchange
                .borrow_mut()
                .add_instrument((*instrument).clone())
                .unwrap();

            let initial_quote = QuoteTick::new(
                instrument.id(),
                Price::from("1000.00"),
                Price::from("1001.00"),
                Quantity::from("10.000"),
                Quantity::from("10.000"),
                UnixNanos::from(1),
                UnixNanos::from(1),
            );
            exchange
                .borrow_mut()
                .process_quote_tick(&initial_quote)
                .unwrap();

            let client_order_id = ClientOrderId::from(format!("O-{rebuild}-{index}").as_str());
            let order = OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument.id())
                .client_order_id(client_order_id)
                .side(OrderSide::Buy)
                .quantity(Quantity::from("1.000"))
                .price(Price::from("1000.00"))
                .build();
            submit_matching_option_limit(&exchange, &cache, &order, UnixNanos::from(2));

            let closed = InstrumentStatus::new(
                instrument.id(),
                MarketStatusAction::Close,
                UnixNanos::from(3),
                UnixNanos::from(3),
                None,
                None,
                None,
                None,
                None,
            );
            exchange
                .borrow_mut()
                .process_instrument_status(closed)
                .unwrap();

            let crossing_quote = QuoteTick::new(
                instrument.id(),
                Price::from("998.00"),
                Price::from("999.00"),
                Quantity::from("10.000"),
                Quantity::from("10.000"),
                UnixNanos::from(100),
                UnixNanos::from(100),
            );
            exchange
                .borrow_mut()
                .process_quote_tick(&crossing_quote)
                .unwrap();

            let reopened = InstrumentStatus::new(
                instrument.id(),
                MarketStatusAction::Trading,
                UnixNanos::from(100),
                UnixNanos::from(100),
                None,
                None,
                None,
                None,
                None,
            );
            exchange
                .borrow_mut()
                .process_instrument_status(reopened)
                .unwrap();
        }

        saving_handler.clear();
        exchange
            .borrow_mut()
            .iterate_matching_engines(UnixNanos::from(100));

        let actual = saving_handler
            .get_messages()
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill.instrument_id),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }
}

#[rstest]
#[case::registered(true)]
#[case::lazy(false)]
fn test_exchange_process_quote_tick(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] registered: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let mut cache = Cache::default();
    cache.add_instrument(instrument.clone()).unwrap();
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L1_MBP,
        Some(Rc::new(RefCell::new(cache))),
    );

    if registered {
        exchange.borrow_mut().add_instrument(instrument).unwrap();
    }

    // process tick
    let quote_tick = QuoteTick::new(
        crypto_perpetual_ethusdt.id,
        Price::from("1000.00"),
        Price::from("1001.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    exchange
        .borrow_mut()
        .process_quote_tick(&quote_tick)
        .unwrap();

    let best_bid_price = exchange
        .borrow()
        .best_bid_price(crypto_perpetual_ethusdt.id);
    assert_eq!(best_bid_price, Some(Price::from("1000.00")));
    let best_ask_price = exchange
        .borrow()
        .best_ask_price(crypto_perpetual_ethusdt.id);
    assert_eq!(best_ask_price, Some(Price::from("1001.00")));
}

#[rstest]
fn test_exchange_process_quote_tick_endpoint(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L1_MBP,
        None,
    );
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    let quote_tick = QuoteTick::new(
        crypto_perpetual_ethusdt.id,
        Price::from("1000.00"),
        Price::from("1001.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    msgbus::send_quote(
        "SimulatedExchange.process_new_quote.BINANCE".into(),
        &quote_tick,
    );

    assert_eq!(
        exchange
            .borrow()
            .best_bid_price(crypto_perpetual_ethusdt.id),
        Some(Price::from("1000.00"))
    );
    assert_eq!(
        exchange
            .borrow()
            .best_ask_price(crypto_perpetual_ethusdt.id),
        Some(Price::from("1001.00"))
    );
}

#[rstest]
fn test_exchange_process_trade_tick(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L1_MBP,
        None,
    );
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());

    // register instrument
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    // process tick
    let trade_tick = TradeTick::new(
        crypto_perpetual_ethusdt.id,
        Price::from("1000.00"),
        Quantity::from("1.000"),
        AggressorSide::Buy,
        TradeId::from("1"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    exchange
        .borrow_mut()
        .process_trade_tick(&trade_tick)
        .unwrap();

    let best_bid_price = exchange
        .borrow()
        .best_bid_price(crypto_perpetual_ethusdt.id);
    assert_eq!(best_bid_price, Some(Price::from("1000.00")));
    let best_ask = exchange
        .borrow()
        .best_ask_price(crypto_perpetual_ethusdt.id);
    assert_eq!(best_ask, Some(Price::from("1000.00")));
}

#[rstest]
#[case::option_contract_call(
    matching_option_contract(OptionKind::Call),
    OrderSide::Buy,
    Price::from("102.00"),
    Price::from("101.00")
)]
#[case::option_contract_put(
    matching_option_contract(OptionKind::Put),
    OrderSide::Sell,
    Price::from("99.00"),
    Price::from("100.00")
)]
#[case::crypto_option_call(
    matching_crypto_option(OptionKind::Call),
    OrderSide::Buy,
    Price::from("102.00"),
    Price::from("101.00")
)]
#[case::crypto_option_put(
    matching_crypto_option(OptionKind::Put),
    OrderSide::Sell,
    Price::from("99.00"),
    Price::from("100.00")
)]
fn test_option_limit_order_crossing_bbo_fills_as_taker(
    #[case] instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[case] limit_price: Price,
    #[case] expected_fill_price: Price,
) {
    let saving_handler = register_order_event_saving_handler();
    let cache = Rc::new(RefCell::new(Cache::default()));
    let exchange = get_exchange(
        instrument.id().venue,
        AccountType::Margin,
        BookType::L1_MBP,
        Some(cache.clone()),
    );
    exchange
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    let quote = matching_option_quote(&instrument, "100.00", "101.00", UnixNanos::from(1));
    exchange.borrow_mut().process_quote_tick(&quote).unwrap();
    let order = matching_option_limit_order(
        instrument.id(),
        ClientOrderId::from("O-OPT-TAKER"),
        side,
        matching_option_quantity(&instrument),
        limit_price,
    );
    submit_matching_option_limit(&exchange, &cache, &order, UnixNanos::from(2));

    let messages = saving_handler.get_messages();
    let fill = matching_option_fill(&messages, order.client_order_id());
    assert_eq!(fill.instrument_id, instrument.id());
    assert_eq!(fill.order_side, side);
    assert_eq!(fill.last_px, expected_fill_price);
    assert_eq!(fill.last_qty, matching_option_quantity(&instrument));
    assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
    assert!(
        exchange
            .borrow()
            .get_open_orders(Some(instrument.id()))
            .is_empty()
    );
}

#[rstest]
fn test_submit_order_list_routes_mixed_instrument_legs_to_own_matching_engine(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let saving_handler = register_order_event_saving_handler();
    let cache = Rc::new(RefCell::new(Cache::default()));
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L1_MBP,
        Some(cache.clone()),
    );
    let eth_instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let mut btcusdt = crypto_perpetual_ethusdt;
    btcusdt.id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    btcusdt.raw_symbol = Symbol::from("BTCUSDT");
    btcusdt.base_currency = Currency::from("BTC");
    let btc_instrument = InstrumentAny::CryptoPerpetual(btcusdt);

    exchange
        .borrow_mut()
        .add_instrument(eth_instrument.clone())
        .unwrap();
    exchange
        .borrow_mut()
        .add_instrument(btc_instrument.clone())
        .unwrap();

    let eth_quote = QuoteTick::new(
        eth_instrument.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    let btc_quote = QuoteTick::new(
        btc_instrument.id(),
        Price::from("200.00"),
        Price::from("201.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    exchange
        .borrow_mut()
        .process_quote_tick(&eth_quote)
        .unwrap();
    exchange
        .borrow_mut()
        .process_quote_tick(&btc_quote)
        .unwrap();

    let eth_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(eth_instrument.id())
        .client_order_id(ClientOrderId::from("O-MIXED-ETH"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .build();
    let btc_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(btc_instrument.id())
        .client_order_id(ClientOrderId::from("O-MIXED-BTC"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .build();
    let orders = vec![eth_order.clone(), btc_order.clone()];
    let account_id = AccountId::test_default();

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::submitted(order, account_id))
            .unwrap();
    }

    let ts_init = UnixNanos::from(2);
    let order_list = OrderList::new(
        OrderListId::from("OL-MIXED-001"),
        eth_order.instrument_id(),
        StrategyId::test_default(),
        orders.iter().map(OrderAny::client_order_id).collect(),
        ts_init,
    );
    let command = SubmitOrderList::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        order_list,
        orders
            .iter()
            .map(|order| order.init_event().clone())
            .collect(),
        None,
        None,
        None,
        UUID4::default(),
        ts_init,
        None,
        None,
    );

    exchange
        .borrow_mut()
        .send(TradingCommand::SubmitOrderList(command));
    exchange.borrow_mut().process(ts_init);

    let messages = saving_handler.get_messages();
    let fill_price = |client_order_id: ClientOrderId| -> Price {
        messages
            .iter()
            .find_map(|event| match event {
                OrderEventAny::Filled(fill) if fill.client_order_id == client_order_id => {
                    Some(fill.last_px)
                }
                _ => None,
            })
            .expect("expected mixed instrument order-list leg fill")
    };

    assert_eq!(
        fill_price(eth_order.client_order_id()),
        Price::from("101.00")
    );
    assert_eq!(
        fill_price(btc_order.client_order_id()),
        Price::from("201.00")
    );
}

#[rstest]
fn test_open_order_accessors_filter_by_instrument_id(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let _saving_handler = register_order_event_saving_handler();
    let cache = Rc::new(RefCell::new(Cache::default()));
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L1_MBP,
        Some(cache.clone()),
    );
    let eth_instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let mut btcusdt = crypto_perpetual_ethusdt;
    btcusdt.id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    btcusdt.raw_symbol = Symbol::from("BTCUSDT");
    btcusdt.base_currency = Currency::from("BTC");
    let btc_instrument = InstrumentAny::CryptoPerpetual(btcusdt);
    let unknown_instrument_id = InstrumentId::from("SOLUSDT-PERP.BINANCE");

    exchange
        .borrow_mut()
        .add_instrument(eth_instrument.clone())
        .unwrap();
    exchange
        .borrow_mut()
        .add_instrument(btc_instrument.clone())
        .unwrap();

    let eth_quote = QuoteTick::new(
        eth_instrument.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    let btc_quote = QuoteTick::new(
        btc_instrument.id(),
        Price::from("200.00"),
        Price::from("201.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    exchange
        .borrow_mut()
        .process_quote_tick(&eth_quote)
        .unwrap();
    exchange
        .borrow_mut()
        .process_quote_tick(&btc_quote)
        .unwrap();

    // Both prices are away from their market, so each order rests rather than fills.
    let eth_bid = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(eth_instrument.id())
        .client_order_id(ClientOrderId::from("O-RESTING-ETH-BID"))
        .side(OrderSide::Buy)
        .price(Price::from("90.00"))
        .quantity(Quantity::from("1.000"))
        .build();
    let btc_ask = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(btc_instrument.id())
        .client_order_id(ClientOrderId::from("O-RESTING-BTC-ASK"))
        .side(OrderSide::Sell)
        .price(Price::from("210.00"))
        .quantity(Quantity::from("1.000"))
        .build();
    submit_matching_option_limit(&exchange, &cache, &eth_bid, UnixNanos::from(2));
    submit_matching_option_limit(&exchange, &cache, &btc_ask, UnixNanos::from(3));

    let exchange = exchange.borrow();

    // No filter aggregates every matching engine.
    assert_eq!(exchange.get_open_orders(None).len(), 2);
    assert_eq!(exchange.get_open_bid_orders(None).len(), 1);
    assert_eq!(exchange.get_open_ask_orders(None).len(), 1);

    // A known instrument returns only its own orders.
    assert_eq!(exchange.get_open_orders(Some(eth_instrument.id())).len(), 1);
    assert_eq!(
        exchange
            .get_open_bid_orders(Some(eth_instrument.id()))
            .len(),
        1
    );
    assert!(
        exchange
            .get_open_ask_orders(Some(eth_instrument.id()))
            .is_empty()
    );
    assert_eq!(exchange.get_open_orders(Some(btc_instrument.id())).len(), 1);
    assert!(
        exchange
            .get_open_bid_orders(Some(btc_instrument.id()))
            .is_empty()
    );
    assert_eq!(
        exchange
            .get_open_ask_orders(Some(btc_instrument.id()))
            .len(),
        1
    );

    // An instrument with no matching engine returns nothing, rather than falling
    // through to the unfiltered branch.
    assert!(
        exchange
            .get_open_orders(Some(unknown_instrument_id))
            .is_empty()
    );
    assert!(
        exchange
            .get_open_bid_orders(Some(unknown_instrument_id))
            .is_empty()
    );
    assert!(
        exchange
            .get_open_ask_orders(Some(unknown_instrument_id))
            .is_empty()
    );
}

#[rstest]
#[case::option_contract_call(
    matching_option_contract(OptionKind::Call),
    OrderSide::Buy,
    Price::from("100.00")
)]
#[case::option_contract_put(
    matching_option_contract(OptionKind::Put),
    OrderSide::Sell,
    Price::from("101.00")
)]
#[case::crypto_option_call(
    matching_crypto_option(OptionKind::Call),
    OrderSide::Buy,
    Price::from("100.00")
)]
#[case::crypto_option_put(
    matching_crypto_option(OptionKind::Put),
    OrderSide::Sell,
    Price::from("101.00")
)]
fn test_option_resting_limit_order_fills_as_maker_when_bbo_trades_through(
    #[case] instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[case] limit_price: Price,
) {
    let saving_handler = register_order_event_saving_handler();
    let cache = Rc::new(RefCell::new(Cache::default()));
    let exchange = get_exchange(
        instrument.id().venue,
        AccountType::Margin,
        BookType::L1_MBP,
        Some(cache.clone()),
    );
    exchange
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    let quote = matching_option_quote(&instrument, "100.00", "101.00", UnixNanos::from(1));
    exchange.borrow_mut().process_quote_tick(&quote).unwrap();
    let order = matching_option_limit_order(
        instrument.id(),
        ClientOrderId::from("O-OPT-MAKER"),
        side,
        matching_option_quantity(&instrument),
        limit_price,
    );
    submit_matching_option_limit(&exchange, &cache, &order, UnixNanos::from(2));

    assert!(
        saving_handler
            .get_messages()
            .iter()
            .all(|event| !matches!(event, OrderEventAny::Filled(_)))
    );
    assert_eq!(
        exchange
            .borrow()
            .get_open_orders(Some(instrument.id()))
            .len(),
        1
    );

    let trade_through_quote = matching_option_trade_through_quote(&instrument, side);
    exchange
        .borrow_mut()
        .process_quote_tick(&trade_through_quote)
        .unwrap();

    let messages = saving_handler.get_messages();
    let fill = matching_option_fill(&messages, order.client_order_id());
    assert_eq!(fill.instrument_id, instrument.id());
    assert_eq!(fill.order_side, side);
    assert_eq!(fill.last_px, limit_price);
    assert_eq!(fill.last_qty, matching_option_quantity(&instrument));
    assert_eq!(fill.liquidity_side, LiquiditySide::Maker);
    assert!(
        exchange
            .borrow()
            .get_open_orders(Some(instrument.id()))
            .is_empty()
    );
}

fn register_order_event_saving_handler() -> TypedIntoMessageSavingHandler<OrderEventAny> {
    let (handler, saving_handler) = get_typed_into_message_saving_handler::<OrderEventAny>(None);
    msgbus::register_order_event_endpoint(MessagingSwitchboard::exec_engine_process(), handler);
    saving_handler
}

fn matching_option_limit_order(
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    side: OrderSide,
    quantity: Quantity,
    price: Price,
) -> OrderAny {
    OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .side(side)
        .quantity(quantity)
        .price(price)
        .build()
}

fn submit_matching_option_limit(
    exchange: &Rc<RefCell<SimulatedExchange>>,
    cache: &Rc<RefCell<Cache>>,
    order: &OrderAny,
    ts_init: UnixNanos,
) {
    let account_id = AccountId::test_default();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(order, account_id))
        .unwrap();

    let command = TradingCommand::SubmitOrder(SubmitOrder::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        order.instrument_id(),
        order.client_order_id(),
        order.init_event().clone(),
        None,
        None,
        None,
        UUID4::default(),
        ts_init,
        None,
        None,
    ));
    exchange.borrow_mut().send(command);
    exchange.borrow_mut().process(ts_init);
}

fn matching_option_fill(
    messages: &[OrderEventAny],
    client_order_id: ClientOrderId,
) -> &OrderFilled {
    messages
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id == client_order_id => Some(fill),
            _ => None,
        })
        .expect("Expected option order fill")
}

fn matching_option_contract(kind: OptionKind) -> InstrumentAny {
    let venue = Venue::new("OPRA");
    let symbol = match kind {
        OptionKind::Call => "AAPL240315C00150000",
        OptionKind::Put => "AAPL240315P00150000",
    };
    InstrumentAny::OptionContract(
        OptionContract::builder()
            .instrument_id(InstrumentId::from(format!("{symbol}.{venue}").as_str()))
            .raw_symbol(Symbol::from(symbol))
            .asset_class(AssetClass::Equity)
            .exchange(Ustr::from(venue.as_str()))
            .underlying(Ustr::from("AAPL"))
            .option_kind(kind)
            .strike_price(Price::from("150.00"))
            .quote_currency(Currency::USD())
            .settlement_currency(Currency::USD())
            .strike_currency(Currency::USD())
            .activation_ns(UnixNanos::default())
            .expiration_ns(UnixNanos::from(2_000_000_000_000_000_000_u64))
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

fn matching_crypto_option(kind: OptionKind) -> InstrumentAny {
    let venue = Venue::new("DERIBIT");
    let symbol = match kind {
        OptionKind::Call => "BTC-28JUN24-50000-C",
        OptionKind::Put => "BTC-28JUN24-50000-P",
    };
    InstrumentAny::CryptoOption(
        CryptoOption::builder()
            .instrument_id(InstrumentId::from(format!("{symbol}.{venue}").as_str()))
            .raw_symbol(Symbol::from(symbol))
            .underlying(Currency::from("BTC"))
            .quote_currency(Currency::from("USD"))
            .strike_currency(Currency::from("USD"))
            .settlement_currency(Currency::from("BTC"))
            .is_inverse(false)
            .option_kind(kind)
            .strike_price(Price::from("50000.00"))
            .activation_ns(UnixNanos::default())
            .expiration_ns(UnixNanos::from(2_000_000_000_000_000_000_u64))
            .price_precision(2)
            .size_precision(1)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.1"))
            .multiplier(Quantity::from(1))
            .lot_size(Quantity::from(1))
            .min_quantity(Quantity::from("0.1"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    )
}

fn matching_option_quote(
    instrument: &InstrumentAny,
    bid: &str,
    ask: &str,
    ts_init: UnixNanos,
) -> QuoteTick {
    QuoteTick::new(
        instrument.id(),
        Price::from(bid),
        Price::from(ask),
        matching_option_quantity(instrument),
        matching_option_quantity(instrument),
        ts_init,
        ts_init,
    )
}

fn matching_option_trade_through_quote(instrument: &InstrumentAny, side: OrderSide) -> QuoteTick {
    match side {
        OrderSide::Buy => matching_option_quote(instrument, "98.00", "99.00", UnixNanos::from(3)),
        OrderSide::Sell => {
            matching_option_quote(instrument, "102.00", "103.00", UnixNanos::from(3))
        }
    }
}

fn matching_option_quantity(instrument: &InstrumentAny) -> Quantity {
    if instrument.size_precision() == 0 {
        Quantity::from(1)
    } else {
        Quantity::from("1.0")
    }
}

#[rstest]
#[case::tick("TICK")]
#[case::tick_imbalance("TICK_IMBALANCE")]
#[case::tick_runs("TICK_RUNS")]
#[case::volume("VOLUME")]
#[case::volume_imbalance("VOLUME_IMBALANCE")]
#[case::volume_runs("VOLUME_RUNS")]
#[case::value("VALUE")]
#[case::value_imbalance("VALUE_IMBALANCE")]
#[case::value_runs("VALUE_RUNS")]
#[case::renko("RENKO")]
fn test_exchange_process_bar_rejects_non_time_aggregation(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] aggregation: &str,
) {
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L1_MBP,
        None,
    );
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    exchange.borrow_mut().add_instrument(instrument).unwrap();
    let bar_type =
        BarType::from(format!("ETHUSDT-PERP.BINANCE-200-{aggregation}-LAST-EXTERNAL").as_str());

    let bar = Bar::new(
        bar_type,
        Price::from("1500.00"),
        Price::from("1505.00"),
        Price::from("1490.00"),
        Price::from("1502.00"),
        Quantity::from("100.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );

    let error = exchange.borrow_mut().process_bar(bar).unwrap_err();

    assert_eq!(
        error.to_string(),
        format!("Bar execution requires time-aggregated bars, received {bar_type}")
    );
    let exchange = exchange.borrow();
    assert_eq!(exchange.best_bid_price(crypto_perpetual_ethusdt.id), None);
    assert_eq!(exchange.best_ask_price(crypto_perpetual_ethusdt.id), None);
}

#[rstest]
#[case::disabled(false, BookType::L1_MBP, "LAST-EXTERNAL")]
#[case::l2(true, BookType::L2_MBP, "LAST-EXTERNAL")]
#[case::l3(true, BookType::L3_MBO, "LAST-EXTERNAL")]
#[case::internal(true, BookType::L1_MBP, "LAST-INTERNAL")]
#[case::mark(true, BookType::L1_MBP, "MARK-EXTERNAL")]
fn test_exchange_process_bar_non_time_aggregation_without_execution(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] bar_execution: bool,
    #[case] book_type: BookType,
    #[case] suffix: &str,
) {
    let config = SimulatedVenueConfig::builder()
        .venue(Venue::new("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(book_type)
        .bar_execution(bar_execution)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    let exchange = get_exchange_with_config(config);
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    exchange.borrow_mut().add_instrument(instrument).unwrap();
    let bar_type = BarType::from(format!("ETHUSDT-PERP.BINANCE-200-VALUE-{suffix}").as_str());

    let bar = Bar::new(
        bar_type,
        Price::from("1500.00"),
        Price::from("1505.00"),
        Price::from("1490.00"),
        Price::from("1502.00"),
        Quantity::from("100.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );

    exchange.borrow_mut().process_bar(bar).unwrap();

    let exchange = exchange.borrow();
    assert_eq!(exchange.best_bid_price(crypto_perpetual_ethusdt.id), None);
    assert_eq!(exchange.best_ask_price(crypto_perpetual_ethusdt.id), None);
}

#[rstest]
fn test_exchange_process_bar_last_bar_spec(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L1_MBP,
        None,
    );
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());

    // register instrument
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    // process bar
    let bar = Bar::new(
        BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL"),
        Price::from("1500.00"),
        Price::from("1505.00"),
        Price::from("1490.00"),
        Price::from("1502.00"),
        Quantity::from("100.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    exchange.borrow_mut().process_bar(bar).unwrap();

    // this will be processed as ticks so both bid and ask will be the same as close of the bar
    let best_bid_price = exchange
        .borrow()
        .best_bid_price(crypto_perpetual_ethusdt.id);
    assert_eq!(best_bid_price, Some(Price::from("1502.00")));
    let best_ask_price = exchange
        .borrow()
        .best_ask_price(crypto_perpetual_ethusdt.id);
    assert_eq!(best_ask_price, Some(Price::from("1502.00")));
}

#[rstest]
fn test_exchange_process_bar_bid_ask_bar_spec(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L1_MBP,
        None,
    );
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());

    // register instrument
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    // create both bid and ask based bars
    // add +1 on ask to make sure it is different from bid
    let bar_bid = Bar::new(
        BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-BID-EXTERNAL"),
        Price::from("1500.00"),
        Price::from("1505.00"),
        Price::from("1490.00"),
        Price::from("1502.00"),
        Quantity::from("100.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    let bar_ask = Bar::new(
        BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-ASK-EXTERNAL"),
        Price::from("1501.00"),
        Price::from("1506.00"),
        Price::from("1491.00"),
        Price::from("1503.00"),
        Quantity::from("100.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );

    // process them
    exchange.borrow_mut().process_bar(bar_bid).unwrap();
    exchange.borrow_mut().process_bar(bar_ask).unwrap();

    // current bid and ask prices will be the corresponding close of the ask and bid bar
    let best_bid_price = exchange
        .borrow()
        .best_bid_price(crypto_perpetual_ethusdt.id);
    assert_eq!(best_bid_price, Some(Price::from("1502.00")));
    let best_ask_price = exchange
        .borrow()
        .best_ask_price(crypto_perpetual_ethusdt.id);
    assert_eq!(best_ask_price, Some(Price::from("1503.00")));
}

#[rstest]
fn test_exchange_process_orderbook_delta(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L2_MBP,
        None,
    );
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());

    // register instrument
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    // create order book delta at both bid and ask with incremented ts init and sequence
    let delta_buy = OrderBookDelta::new(
        crypto_perpetual_ethusdt.id,
        BookAction::Add,
        BookOrder::new(
            OrderSide::Buy,
            Price::from("1000.00"),
            Quantity::from("1.000"),
            1,
        ),
        0,
        0,
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    let delta_sell = OrderBookDelta::new(
        crypto_perpetual_ethusdt.id,
        BookAction::Add,
        BookOrder::new(
            OrderSide::Sell,
            Price::from("1001.00"),
            Quantity::from("1.000"),
            1,
        ),
        0,
        1,
        UnixNanos::from(2),
        UnixNanos::from(2),
    );

    // process both deltas
    exchange
        .borrow_mut()
        .process_order_book_delta(delta_buy)
        .unwrap();
    exchange
        .borrow_mut()
        .process_order_book_delta(delta_sell)
        .unwrap();

    let book = exchange
        .borrow()
        .get_book(crypto_perpetual_ethusdt.id)
        .unwrap()
        .clone();
    assert_eq!(book.update_count, 2);
    assert_eq!(book.sequence, 1);
    assert_eq!(book.ts_last, UnixNanos::from(2));
    let best_bid_price = exchange
        .borrow()
        .best_bid_price(crypto_perpetual_ethusdt.id);
    assert_eq!(best_bid_price, Some(Price::from("1000.00")));
    let best_ask_price = exchange
        .borrow()
        .best_ask_price(crypto_perpetual_ethusdt.id);
    assert_eq!(best_ask_price, Some(Price::from("1001.00")));
}

#[rstest]
fn test_exchange_process_orderbook_deltas(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L2_MBP,
        None,
    );
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());

    // register instrument
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    // create two sell order book deltas with same timestamps and higher sequence
    let delta_sell_1 = OrderBookDelta::new(
        crypto_perpetual_ethusdt.id,
        BookAction::Add,
        BookOrder::new(
            OrderSide::Sell,
            Price::from("1000.00"),
            Quantity::from("3.000"),
            1,
        ),
        0,
        0,
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    let delta_sell_2 = OrderBookDelta::new(
        crypto_perpetual_ethusdt.id,
        BookAction::Add,
        BookOrder::new(
            OrderSide::Sell,
            Price::from("1001.00"),
            Quantity::from("1.000"),
            1,
        ),
        0,
        1,
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    let orderbook_deltas = OrderBookDeltas::new(
        crypto_perpetual_ethusdt.id,
        vec![delta_sell_1, delta_sell_2],
    );

    // process both deltas
    exchange
        .borrow_mut()
        .process_order_book_deltas(&orderbook_deltas)
        .unwrap();

    let book = exchange
        .borrow()
        .get_book(crypto_perpetual_ethusdt.id)
        .unwrap()
        .clone();
    assert_eq!(book.update_count, 2);
    assert_eq!(book.sequence, 1);
    assert_eq!(book.ts_last, UnixNanos::from(1));
    let best_bid_price = exchange
        .borrow()
        .best_bid_price(crypto_perpetual_ethusdt.id);
    // no bid orders in orderbook deltas
    assert_eq!(best_bid_price, None);
    let best_ask_price = exchange
        .borrow()
        .best_ask_price(crypto_perpetual_ethusdt.id);
    // best ask price is the first order in orderbook deltas
    assert_eq!(best_ask_price, Some(Price::from("1000.00")));
}

#[rstest]
fn test_exchange_process_instrument_status(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L2_MBP,
        None,
    );
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());

    // register instrument
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    let instrument_status = InstrumentStatus::new(
        crypto_perpetual_ethusdt.id,
        MarketStatusAction::Close, // close the market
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
        .process_instrument_status(instrument_status)
        .unwrap();

    let market_status = exchange
        .borrow()
        .get_matching_engine(&crypto_perpetual_ethusdt.id)
        .unwrap()
        .market_status;
    assert_eq!(market_status, MarketStatus::Closed);
}

#[rstest]
fn test_accounting() {
    let account_type = AccountType::Margin;
    let mut cache = Cache::default();
    let (handler, saving_handler) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), handler);
    let margin_account = MarginAccount::new(
        AccountState::new(
            AccountId::from("SIM-001"),
            account_type,
            vec![AccountBalance::new(
                Money::from("1000 USD"),
                Money::from("0 USD"),
                Money::from("1000 USD"),
            )],
            vec![],
            false,
            UUID4::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        ),
        false,
    );
    let () = cache
        .add_account(AccountAny::Margin(margin_account))
        .unwrap();
    // build indexes
    cache.build_index();

    let exchange = get_exchange(
        Venue::new("SIM"),
        account_type,
        BookType::L2_MBP,
        Some(Rc::new(RefCell::new(cache))),
    );
    exchange.borrow_mut().initialize_account();

    // Test adjust account, increase balance by 500 USD
    exchange.borrow_mut().adjust_account(Money::from("500 USD"));

    // Check if we received two messages, one for initial account state and one for adjusted account state
    let messages = saving_handler.get_messages();
    assert_eq!(messages.len(), 2);
    let account_state_first = messages.first().unwrap();
    let account_state_second = messages.last().unwrap();

    assert_eq!(account_state_first.balances.len(), 1);
    let current_balance = account_state_first.balances[0];
    assert_eq!(current_balance.free, Money::new(1000.0, Currency::USD()));
    assert_eq!(current_balance.locked, Money::new(0.0, Currency::USD()));
    assert_eq!(current_balance.total, Money::new(1000.0, Currency::USD()));

    assert_eq!(account_state_second.balances.len(), 1);
    let current_balance = account_state_second.balances[0];
    assert_eq!(current_balance.free, Money::new(1500.0, Currency::USD()));
    assert_eq!(current_balance.locked, Money::new(0.0, Currency::USD()));
    assert_eq!(current_balance.total, Money::new(1500.0, Currency::USD()));
}

#[rstest]
fn test_adjust_account_overflow_emits_no_state() {
    let account_type = AccountType::Margin;
    let usd = Currency::USD();
    let maximum = Money::from_raw(MONEY_RAW_MAX, usd);
    let mut cache = Cache::default();
    let (handler, saving_handler) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), handler);
    let margin_account = MarginAccount::new(
        AccountState::new(
            AccountId::from("SIM-001"),
            account_type,
            vec![AccountBalance::new(maximum, Money::zero(usd), maximum)],
            vec![],
            false,
            UUID4::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        ),
        false,
    );
    cache
        .add_account(AccountAny::Margin(margin_account))
        .unwrap();
    cache.build_index();
    let exchange = get_exchange(
        Venue::new("SIM"),
        account_type,
        BookType::L2_MBP,
        Some(Rc::new(RefCell::new(cache))),
    );
    exchange.borrow_mut().initialize_account();

    let adjusted = exchange
        .borrow_mut()
        .adjust_account(Money::from("0.01 USD"));

    assert!(!adjusted);
    assert_eq!(saving_handler.get_messages().len(), 1);
}

// The long position pays `rate` on 1000 USDT of notional, against 100 USDT of margins
#[rstest]
#[case::payment_below_margins("0.001", "100 USDT", "99 USDT")]
#[case::receipt_back_to_margins("-0.001", "99 USDT", "100 USDT")]
fn test_funding_settlement_caps_locked_margin_at_total(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] rate: &str,
    #[case] total_before: &str,
    #[case] total_after: &str,
) {
    let account_id = AccountId::from("BINANCE-001");
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let total_before = Money::from(total_before);
    let instrument_margin = MarginBalance::new(
        Money::from("40 USDT"),
        Money::from("20 USDT"),
        Some(crypto_perpetual_ethusdt.id),
    );
    let account_margin = MarginBalance::new(Money::from("20 USDT"), Money::from("20 USDT"), None);
    let margin_account = MarginAccount::new(
        AccountState::new(
            account_id,
            AccountType::Margin,
            vec![AccountBalance::new(
                total_before,
                total_before,
                Money::from("0 USDT"),
            )],
            vec![instrument_margin, account_margin],
            false,
            UUID4::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        ),
        true,
    );
    let mut cache = Cache::default();
    cache
        .add_account(AccountAny::Margin(margin_account))
        .unwrap();
    cache.build_index();
    cache.add_instrument(instrument.clone()).unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(crypto_perpetual_ethusdt.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-001")),
        None,
        Some(Price::from("1000.00")),
        Some(Quantity::from("1.000")),
        None,
        Some(Money::from("0 USDT")),
        Some(UnixNanos::from(1)),
        Some(account_id),
    );
    let position = Position::new(&instrument, fill.into());
    cache.add_position(&position, OmsType::Netting).unwrap();
    cache
        .add_mark_price(MarkPriceUpdate::new(
            crypto_perpetual_ethusdt.id,
            Price::from("1000.00"),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();

    let cache = Rc::new(RefCell::new(cache));
    let (account_handler, account_saver) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), account_handler);
    let exchange = build_exchange_with_options(
        Venue::new("BINANCE"),
        AccountType::Margin,
        false,
        false,
        cache,
    );
    exchange.borrow_mut().add_instrument(instrument).unwrap();
    let settlement_ns = UnixNanos::from(3);
    exchange
        .borrow_mut()
        .process_funding_rate(FundingRateUpdate::new(
            crypto_perpetual_ethusdt.id,
            Decimal::from_str(rate).unwrap(),
            Some(480),
            Some(settlement_ns),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();
    exchange
        .borrow_mut()
        .process_funding_settlement(crypto_perpetual_ethusdt.id, settlement_ns)
        .unwrap();

    // Locked is the 100 USDT of margins capped at the total, as the margin recompute would set it
    let total_after = Money::from(total_after);
    let locked_after = total_after.min(Money::from("100 USDT"));
    let account_states = account_saver.get_messages();
    let [state] = account_states.as_slice() else {
        panic!("expected one account state, was {}", account_states.len());
    };
    let [balance] = state.balances.as_slice() else {
        panic!("expected one balance");
    };
    assert_eq!(balance.total, total_after);
    assert_eq!(balance.locked, locked_after);
    assert_eq!(balance.free, total_after - locked_after);
    assert_eq!(state.margins, vec![instrument_margin, account_margin]);
}

#[rstest]
fn test_process_funding_rate_settles_open_position(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let account_id = AccountId::from("BINANCE-001");
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let mut cache = Cache::default();
    pre_populate_margin_account_with_balance(&mut cache, "BINANCE-001", Money::from("1000 USDT"));
    cache.add_instrument(instrument.clone()).unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(crypto_perpetual_ethusdt.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-001")),
        None,
        Some(Price::from("1000.00")),
        Some(Quantity::from("1.000")),
        None,
        Some(Money::from("0 USDT")),
        Some(UnixNanos::from(1)),
        Some(account_id),
    );
    let position = Position::new(&instrument, fill.into());
    let position_id = position.id;
    cache.add_position(&position, OmsType::Netting).unwrap();
    cache
        .add_mark_price(MarkPriceUpdate::new(
            crypto_perpetual_ethusdt.id,
            Price::from("1000.00"),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();

    let cache = Rc::new(RefCell::new(cache));
    let publication_order = Rc::new(RefCell::new(Vec::new()));
    let (account_handler, account_saver) = get_typed_message_saving_handler::<AccountState>(None);
    let account_order = publication_order.clone();
    let account_cache = cache.clone();

    let account_handler = TypedHandler::from(move |state: &AccountState| {
        assert_eq!(
            account_cache
                .borrow()
                .position(&position_id)
                .unwrap()
                .realized_pnl,
            Some(Money::from("-1 USDT")),
        );
        account_order.borrow_mut().push("account");
        account_handler.handle(state);
    });

    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), account_handler);
    let (position_handler, position_saver) =
        get_typed_message_saving_handler::<PositionEvent>(None);
    let position_order = publication_order.clone();
    let position_handler = TypedHandler::from(move |event: &PositionEvent| {
        position_order.borrow_mut().push("position");
        position_handler.handle(event);
    });

    msgbus::subscribe_position_events("events.position.*".into(), position_handler, None);
    let (settlement_handler, settlement_saver) = get_any_saving_handler::<FundingSettlement>(None);
    let settlement_order = publication_order.clone();
    let settlement_handler =
        ShareableMessageHandler::from_typed(move |event: &FundingSettlement| {
            settlement_order.borrow_mut().push("settlement");
            settlement_handler.handle(event);
        });

    msgbus::subscribe_any(
        "events.funding_settlements.*".into(),
        settlement_handler,
        None,
    );

    let exchange = build_exchange_with_options(
        Venue::new("BINANCE"),
        AccountType::Margin,
        false,
        false,
        cache.clone(),
    );
    exchange.borrow_mut().add_instrument(instrument).unwrap();
    let settlement_ns = UnixNanos::from(3);
    let scheduled_first = exchange
        .borrow_mut()
        .process_funding_rate(FundingRateUpdate::new(
            crypto_perpetual_ethusdt.id,
            Decimal::from_str("0.002").unwrap(),
            Some(480),
            Some(settlement_ns),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ));
    let scheduled = exchange
        .borrow_mut()
        .process_funding_rate(FundingRateUpdate::new(
            crypto_perpetual_ethusdt.id,
            Decimal::from_str("0.001").unwrap(),
            Some(480),
            Some(settlement_ns),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ));
    assert_eq!(scheduled_first.unwrap(), Some(settlement_ns));
    assert_eq!(scheduled.unwrap(), Some(settlement_ns));
    assert!(account_saver.get_messages().is_empty());
    assert!(position_saver.get_messages().is_empty());
    assert!(settlement_saver.get_messages().is_empty());

    exchange
        .borrow_mut()
        .process_funding_settlement(crypto_perpetual_ethusdt.id, settlement_ns)
        .unwrap();

    let position = cache.borrow().position_owned(&position_id).unwrap();
    let account_states = account_saver.get_messages();
    let position_events = position_saver.get_messages();
    let settlements = settlement_saver.get_messages();
    let [settlement] = settlements.as_slice() else {
        panic!("expected one FundingSettlement");
    };
    let [PositionEvent::PositionAdjusted(adjustment)] = position_events.as_slice() else {
        panic!("expected one PositionAdjusted event");
    };
    let [account_state] = account_states.as_slice() else {
        panic!("expected one AccountState");
    };

    assert_eq!(settlement.rate, Decimal::from_str("0.001").unwrap());
    assert_eq!(settlement.ts_event, settlement_ns);
    assert_eq!(position.adjustments.len(), 1);
    assert_eq!(position.realized_pnl, Some(Money::from("-1 USDT")));
    assert_eq!(adjustment.adjustment_type, PositionAdjustmentType::Funding);
    assert_eq!(adjustment.pnl_change, Some(Money::from("-1 USDT")));
    assert_eq!(account_state.balances[0].total, Money::from("999 USDT"));
    assert_eq!(
        *publication_order.borrow(),
        ["account", "settlement", "position"]
    );
}

// Opens a 1 ETH long at 1000 USDT on a single-currency margin account holding `balance`,
// with a mark price of 1000 USDT and a 1% funding rate due at the returned boundary
fn setup_single_currency_funding(
    instrument: &CryptoPerpetual,
    balance: Money,
) -> (
    Rc<RefCell<Cache>>,
    Rc<RefCell<SimulatedExchange>>,
    PositionId,
    UnixNanos,
) {
    let account_id = AccountId::from("BINANCE-001");
    let instrument_any = InstrumentAny::CryptoPerpetual(instrument.clone());
    let mut cache = Cache::default();
    let margin_account = MarginAccount::new(
        AccountState::new(
            account_id,
            AccountType::Margin,
            vec![AccountBalance::new(
                balance,
                Money::zero(balance.currency),
                balance,
            )],
            vec![],
            false,
            UUID4::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            Some(balance.currency),
        ),
        false,
    );
    cache
        .add_account(AccountAny::Margin(margin_account))
        .unwrap();
    cache.build_index();
    cache.add_instrument(instrument_any.clone()).unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument_any,
        Some(TradeId::from("T-001")),
        None,
        Some(Price::from("1000.00")),
        Some(Quantity::from("1.000")),
        None,
        Some(Money::from("0 USDT")),
        Some(UnixNanos::from(1)),
        Some(account_id),
    );
    let position = Position::new(&instrument_any, fill.into());
    cache.add_position(&position, OmsType::Netting).unwrap();
    cache
        .add_mark_price(MarkPriceUpdate::new(
            instrument.id,
            Price::from("1000.00"),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();

    let cache = Rc::new(RefCell::new(cache));
    let exchange = build_exchange_with_options(
        Venue::new("BINANCE"),
        AccountType::Margin,
        false,
        false,
        cache.clone(),
    );
    exchange
        .borrow_mut()
        .add_instrument(instrument_any)
        .unwrap();
    let settlement_ns = UnixNanos::from(3);
    exchange
        .borrow_mut()
        .process_funding_rate(FundingRateUpdate::new(
            instrument.id,
            Decimal::from_str("0.01").unwrap(),
            Some(480),
            Some(settlement_ns),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();

    (cache, exchange, position.id, settlement_ns)
}

fn add_usdtusd_quote(cache: &Rc<RefCell<Cache>>) {
    let usdtusd = default_fx_ccy(Symbol::from("USDT/USD"), Some(Venue::new("BINANCE")));
    let usdtusd_id = usdtusd.id;
    let mut cache = cache.borrow_mut();
    cache
        .add_instrument(InstrumentAny::CurrencyPair(usdtusd))
        .unwrap();
    cache
        .add_quote(QuoteTick::new(
            usdtusd_id,
            Price::from("0.99000"),
            Price::from("1.00000"),
            Quantity::from("1000000"),
            Quantity::from("1000000"),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();
}

// The long pays 1% of 1000 USDT, so -10 USDT. A USD account receives it at the
// USDT/USD mid of 0.995 (bid 0.99, ask 1.00), so -9.95 USD, while a USDT account
// needs no rate. The position's PnL stays in USDT either way.
#[rstest]
#[case::usd_base_converted(Money::from("1000 USD"), true, Money::from("990.05 USD"))]
#[case::settlement_currency_base(Money::from("1000 USDT"), false, Money::from("990 USDT"))]
fn test_process_funding_rate_settles_in_single_currency_account_base(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] balance: Money,
    #[case] with_xrate: bool,
    #[case] expected_total: Money,
) {
    let (account_handler, account_saver) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), account_handler);
    let (position_handler, position_saver) =
        get_typed_message_saving_handler::<PositionEvent>(None);
    msgbus::subscribe_position_events("events.position.*".into(), position_handler, None);
    let (cache, exchange, position_id, settlement_ns) =
        setup_single_currency_funding(&crypto_perpetual_ethusdt, balance);

    if with_xrate {
        add_usdtusd_quote(&cache);
    }

    exchange
        .borrow_mut()
        .process_funding_settlement(crypto_perpetual_ethusdt.id, settlement_ns)
        .unwrap();

    let position = cache.borrow().position_owned(&position_id).unwrap();
    let position_events = position_saver.get_messages();
    let [PositionEvent::PositionAdjusted(adjustment)] = position_events.as_slice() else {
        panic!("expected one PositionAdjusted event");
    };
    let account_states = account_saver.get_messages();
    let [account_state] = account_states.as_slice() else {
        panic!("expected one AccountState");
    };
    assert_eq!(adjustment.pnl_change, Some(Money::from("-10 USDT")));
    assert_eq!(position.realized_pnl, Some(Money::from("-10 USDT")));
    assert_eq!(account_state.balances.len(), 1);
    assert_eq!(account_state.balances[0].total, expected_total);
    assert_eq!(account_state.balances[0].free, expected_total);
}

#[rstest]
fn test_process_funding_rate_without_xrate_for_account_base_retries(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let (account_handler, account_saver) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), account_handler);
    let (settlement_handler, settlement_saver) = get_any_saving_handler::<FundingSettlement>(None);
    msgbus::subscribe_any(
        "events.funding_settlements.*".into(),
        settlement_handler,
        None,
    );
    let (cache, exchange, position_id, settlement_ns) =
        setup_single_currency_funding(&crypto_perpetual_ethusdt, Money::from("1000 USD"));

    exchange
        .borrow_mut()
        .process_funding_settlement(crypto_perpetual_ethusdt.id, settlement_ns)
        .unwrap();

    assert!(settlement_saver.get_messages().is_empty());
    assert!(account_saver.get_messages().is_empty());
    let position = cache.borrow().position_owned(&position_id).unwrap();
    assert!(position.adjustments.is_empty());
    assert_eq!(position.realized_pnl, Some(Money::from("0 USDT")));

    add_usdtusd_quote(&cache);
    exchange
        .borrow_mut()
        .process_funding_settlement(crypto_perpetual_ethusdt.id, settlement_ns)
        .unwrap();

    assert_eq!(settlement_saver.get_messages().len(), 1);
    let account_states = account_saver.get_messages();
    let [account_state] = account_states.as_slice() else {
        panic!("expected one AccountState");
    };
    assert_eq!(account_state.balances[0].total, Money::from("990.05 USD"));
}

#[rstest]
fn test_position_flip_retains_opening_leg_after_database_update_failure(audusd_sim: CurrencyPair) {
    let (database, control) = TestCacheDatabaseControl::create();
    let mut cache = Cache::new(None, Some(Box::new(database)));
    pre_populate_cash_account(&mut cache, "SIM-001");
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    cache.add_instrument(instrument.clone()).unwrap();
    let opening_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-DB-OPEN"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .build();
    let opening = TestOrderEventStubs::filled(
        &opening_order,
        &instrument,
        Some(TradeId::from("T-DB-OPEN")),
        Some(PositionId::from("P-DB-FLIP")),
        Some(Price::from("1.00000")),
        None,
        None,
        Some(Money::zero(Currency::USD())),
        Some(UnixNanos::from(1)),
        Some(AccountId::from("SIM-001")),
    );
    let position = Position::new(&instrument, opening.into());
    cache.add_position(&position, OmsType::Netting).unwrap();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-DB-REVERSE"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(2))
        .build();
    cache
        .add_order(order.clone(), Some(position.id), None, true)
        .unwrap();
    let cache = Rc::new(RefCell::new(cache));

    let mut engine = ExecutionEngine::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        None,
    );
    let account_id = AccountId::from("SIM-001");
    let venue_order_id = VenueOrderId::from("V-DB-REVERSE");
    engine.process(&TestOrderEventStubs::submitted(&order, account_id));
    engine.process(&TestOrderEventStubs::accepted(
        &order,
        account_id,
        venue_order_id,
    ));
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-DB-REVERSE")),
        Some(position.id),
        Some(Price::from("2.00000")),
        None,
        None,
        Some(Money::zero(Currency::USD())),
        Some(UnixNanos::from(2)),
        Some(account_id),
    );
    let (handler, saver) = get_typed_message_saving_handler::<PositionEvent>(None);
    msgbus::subscribe_position_events("events.position.*".into(), handler, None);
    control.set_fail_update_position(true);

    engine.process(&fill);

    let cache = cache.borrow();
    let current = cache.position(&position.id).unwrap();
    assert_eq!(current.signed_qty, dec!(-1));
    assert_eq!(current.quantity, Quantity::from(1));
    assert_eq!(current.avg_px_open, dec!(2));
    let snapshots = cache.position_snapshots(Some(&position.id), None);
    assert_eq!(snapshots.len(), 1);
    assert!(snapshots[0].is_closed());
    assert_eq!(snapshots[0].realized_pnl, Some(Money::from("1 USD")));
    let events = saver.get_messages();

    let [
        PositionEvent::PositionClosed(closed),
        PositionEvent::PositionOpened(opened),
    ] = events.as_slice()
    else {
        panic!("expected PositionClosed and PositionOpened events");
    };

    assert_eq!(closed.position_id, position.id);
    assert_eq!(closed.realized_pnl, Some(Money::from("1 USD")));
    assert_eq!(opened.position_id, position.id);
    assert_eq!(opened.quantity, Quantity::from(1));
    assert_eq!(opened.avg_px_open, dec!(2));
}

#[rstest]
fn test_process_funding_rate_keeps_settlement_when_database_update_fails(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let account_id = AccountId::from("BINANCE-001");
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let (database, database_control) = TestCacheDatabaseControl::create();
    let mut cache = Cache::new(None, Some(Box::new(database)));
    pre_populate_margin_account_with_balance(&mut cache, "BINANCE-001", Money::from("1000 USDT"));
    cache.add_instrument(instrument.clone()).unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(crypto_perpetual_ethusdt.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-001")),
        None,
        Some(Price::from("1000.00")),
        Some(Quantity::from("1.000")),
        None,
        Some(Money::from("0 USDT")),
        Some(UnixNanos::from(1)),
        Some(account_id),
    );
    let position = Position::new(&instrument, fill.into());
    let position_id = position.id;
    cache.add_position(&position, OmsType::Netting).unwrap();
    cache
        .add_mark_price(MarkPriceUpdate::new(
            crypto_perpetual_ethusdt.id,
            Price::from("1000.00"),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();

    let cache = Rc::new(RefCell::new(cache));
    let (position_handler, position_saver) =
        get_typed_message_saving_handler::<PositionEvent>(None);
    msgbus::subscribe_position_events("events.position.*".into(), position_handler, None);
    let (account_handler, account_saver) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), account_handler);
    let (settlement_handler, settlement_saver) = get_any_saving_handler::<FundingSettlement>(None);
    msgbus::subscribe_any(
        "events.funding_settlements.*".into(),
        settlement_handler,
        None,
    );
    let exchange = build_exchange_with_options(
        Venue::new("BINANCE"),
        AccountType::Margin,
        false,
        false,
        cache.clone(),
    );
    exchange.borrow_mut().add_instrument(instrument).unwrap();
    let settlement_ns = UnixNanos::from(3);
    exchange
        .borrow_mut()
        .process_funding_rate(FundingRateUpdate::new(
            crypto_perpetual_ethusdt.id,
            Decimal::from_str("0.001").unwrap(),
            Some(480),
            Some(settlement_ns),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();
    database_control.set_fail_update_position(true);

    exchange
        .borrow_mut()
        .process_funding_settlement(crypto_perpetual_ethusdt.id, settlement_ns)
        .unwrap();

    let cached_position = cache.borrow().position_owned(&position_id).unwrap();
    let events = position_saver.get_messages();

    let [PositionEvent::PositionAdjusted(adjustment)] = events.as_slice() else {
        panic!("expected one PositionAdjusted event");
    };

    let settlements = settlement_saver.get_messages();

    let [settlement] = settlements.as_slice() else {
        panic!("expected one FundingSettlement");
    };

    assert_eq!(cached_position.adjustments, vec![*adjustment]);
    assert_eq!(cached_position.realized_pnl, Some(Money::from("-1 USDT")));
    assert_eq!(adjustment.position_id, position_id);
    assert_eq!(adjustment.adjustment_type, PositionAdjustmentType::Funding);
    assert_eq!(adjustment.pnl_change, Some(Money::from("-1 USDT")));
    assert_eq!(settlement.rate, Decimal::from_str("0.001").unwrap());
    assert_eq!(settlement.ts_event, settlement_ns);

    database_control.set_fail_update_position(false);
    exchange
        .borrow_mut()
        .process_funding_settlement(crypto_perpetual_ethusdt.id, settlement_ns)
        .unwrap();
    assert_eq!(settlement_saver.get_messages(), settlements);
    assert_eq!(
        serde_json::to_value(position_saver.get_messages()).unwrap(),
        serde_json::to_value(&events).unwrap()
    );
    let after_retry = cache.borrow().position_owned(&position_id).unwrap();
    assert_eq!(after_retry.adjustments, vec![*adjustment]);
    assert_eq!(after_retry.realized_pnl, Some(Money::from("-1 USDT")));
    let account_events = account_saver.get_messages();
    assert_eq!(account_events.len(), 1);
    assert_eq!(account_events[0].balances[0].total, Money::from("999 USDT"));
}

// Two open long positions on the instrument, in the order the exchange settles them, with
// the cache backed by a recording test database and a mark price to value them at
fn setup_two_position_funding(
    instrument: &CryptoPerpetual,
) -> (Rc<RefCell<Cache>>, TestCacheDatabaseControl, Vec<Position>) {
    let account_id = AccountId::from("BINANCE-001");
    let instrument_any = InstrumentAny::CryptoPerpetual(instrument.clone());
    let (database, database_control) = TestCacheDatabaseControl::create();
    let mut cache = Cache::new(None, Some(Box::new(database)));
    pre_populate_margin_account_with_balance(&mut cache, "BINANCE-001", Money::from("1000 USDT"));
    cache.add_instrument(instrument_any.clone()).unwrap();

    for (index, position_id) in ["P-FUND-1", "P-FUND-2"].into_iter().enumerate() {
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from(format!("O-FUND-{index}").as_str()))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .build();
        let fill = TestOrderEventStubs::filled(
            &order,
            &instrument_any,
            Some(TradeId::from(format!("T-FUND-{index}").as_str())),
            Some(PositionId::from(position_id)),
            Some(Price::from("1000.00")),
            Some(Quantity::from("1.000")),
            None,
            Some(Money::from("0 USDT")),
            Some(UnixNanos::from(1)),
            Some(account_id),
        );
        let position = Position::new(&instrument_any, fill.into());
        cache.add_position(&position, OmsType::Hedging).unwrap();
    }
    cache
        .add_mark_price(MarkPriceUpdate::new(
            instrument.id,
            Price::from("1000.00"),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();

    let positions: Vec<Position> = cache
        .positions_open(
            Some(&instrument.id.venue),
            Some(&instrument.id),
            None,
            Some(&account_id),
            None,
        )
        .into_iter()
        .map(|position| position.clone_without_events())
        .collect();
    assert_eq!(positions.len(), 2);

    (Rc::new(RefCell::new(cache)), database_control, positions)
}

fn settle_funding_once(cache: &Rc<RefCell<Cache>>, instrument: &CryptoPerpetual) {
    let exchange = build_exchange_with_options(
        Venue::new("BINANCE"),
        AccountType::Margin,
        false,
        false,
        cache.clone(),
    );
    exchange
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(instrument.clone()))
        .unwrap();
    let settlement_ns = UnixNanos::from(3);
    exchange
        .borrow_mut()
        .process_funding_rate(FundingRateUpdate::new(
            instrument.id,
            Decimal::from_str("0.001").unwrap(),
            Some(480),
            Some(settlement_ns),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();
    exchange
        .borrow_mut()
        .process_funding_settlement(instrument.id, settlement_ns)
        .unwrap();
}

#[rstest]
fn test_process_funding_rate_settles_all_positions_when_later_write_fails(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let (cache, database_control, positions) =
        setup_two_position_funding(&crypto_perpetual_ethusdt);
    let (account_handler, account_saver) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), account_handler);
    let (settlement_handler, settlement_saver) = get_any_saving_handler::<FundingSettlement>(None);
    msgbus::subscribe_any(
        "events.funding_settlements.*".into(),
        settlement_handler,
        None,
    );
    database_control.set_fail_update_position_id(Some(positions[1].id));

    settle_funding_once(&cache, &crypto_perpetual_ethusdt);
    for original in &positions {
        let cached = cache.borrow().position_owned(&original.id).unwrap();
        assert_eq!(cached.adjustments.len(), 1);
        assert_eq!(
            cached.adjustments[0].adjustment_type,
            PositionAdjustmentType::Funding
        );
        assert_eq!(
            cached.adjustments[0].pnl_change,
            Some(Money::from("-1 USDT"))
        );
        assert_eq!(cached.realized_pnl, Some(Money::from("-1 USDT")));
    }

    let persisted = database_control.updated_positions();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].id, positions[0].id);
    assert_eq!(persisted[0].realized_pnl, Some(Money::from("-1 USDT")));
    assert_eq!(persisted[0].adjustments.len(), 1);
    let settlements = settlement_saver.get_messages();
    assert_eq!(settlements.len(), 1);
    assert_eq!(settlements[0].rate, Decimal::from_str("0.001").unwrap());
    assert_eq!(settlements[0].ts_event, UnixNanos::from(3));
    let account_events = account_saver.get_messages();
    assert_eq!(account_events.len(), 1);
    assert_eq!(account_events[0].balances[0].total, Money::from("998 USDT"));
}

#[rstest]
fn test_process_funding_rate_returns_instrument_boundary() {
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L1_MBP,
        None,
    );
    let first_boundary = UnixNanos::from(3);
    let second_boundary = UnixNanos::from(4);
    let first_instrument = InstrumentId::from("ETHUSDT-PERP.BINANCE");
    let second_instrument = InstrumentId::from("BTCUSDT-PERP.BINANCE");

    let first_scheduled = exchange
        .borrow_mut()
        .process_funding_rate(FundingRateUpdate::new(
            first_instrument,
            Decimal::from_str("0.001").unwrap(),
            Some(480),
            Some(first_boundary),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ));
    let second_scheduled = exchange
        .borrow_mut()
        .process_funding_rate(FundingRateUpdate::new(
            second_instrument,
            Decimal::from_str("0.002").unwrap(),
            Some(480),
            Some(second_boundary),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ));

    assert_eq!(first_scheduled.unwrap(), Some(first_boundary));
    assert_eq!(second_scheduled.unwrap(), Some(second_boundary));
}

#[rstest]
fn test_process_funding_rate_invalid_notional_emits_nothing_and_can_retry() {
    let inverse = btcusd_bybit();
    let instrument = InstrumentAny::CryptoPerpetual(inverse.clone());
    let account_id = AccountId::from("BYBIT-001");
    let mut cache = Cache::default();
    pre_populate_margin_account_with_balance(&mut cache, "BYBIT-001", Money::from("100 BTC"));
    cache.add_instrument(instrument.clone()).unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(inverse.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100000"))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-INVERSE-ZERO")),
        None,
        Some(Price::from("10000.0")),
        Some(Quantity::from("100000")),
        None,
        Some(Money::from("0 BTC")),
        Some(UnixNanos::from(1)),
        Some(account_id),
    );
    let position = Position::new(&instrument, fill.into());
    cache.add_position(&position, OmsType::Netting).unwrap();
    cache
        .add_mark_price(MarkPriceUpdate::new(
            inverse.id,
            Price::from("0.0"),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();

    let cache = Rc::new(RefCell::new(cache));
    let (settlement_handler, settlement_saver) = get_any_saving_handler::<FundingSettlement>(None);
    msgbus::subscribe_any(
        "events.funding_settlements.*".into(),
        settlement_handler,
        None,
    );
    let exchange = build_exchange_with_options(
        Venue::new("BYBIT"),
        AccountType::Margin,
        false,
        false,
        cache.clone(),
    );
    exchange.borrow_mut().add_instrument(instrument).unwrap();
    let settlement_ns = UnixNanos::from(3);
    exchange
        .borrow_mut()
        .process_funding_rate(FundingRateUpdate::new(
            inverse.id,
            Decimal::from_str("0.001").unwrap(),
            Some(480),
            Some(settlement_ns),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();

    exchange
        .borrow_mut()
        .process_funding_settlement(inverse.id, settlement_ns)
        .unwrap();
    assert!(settlement_saver.get_messages().is_empty());
    assert!(
        cache
            .borrow()
            .position(&position.id)
            .unwrap()
            .adjustments
            .is_empty()
    );

    cache
        .borrow_mut()
        .add_mark_price(MarkPriceUpdate::new(
            inverse.id,
            Price::from("10000.0"),
            UnixNanos::from(3),
            UnixNanos::from(3),
        ))
        .unwrap();
    exchange
        .borrow_mut()
        .process_funding_settlement(inverse.id, settlement_ns)
        .unwrap();

    assert_eq!(settlement_saver.get_messages().len(), 1);
    assert_eq!(
        cache
            .borrow()
            .position(&position.id)
            .unwrap()
            .adjustments
            .len(),
        1
    );
}

#[rstest]
fn test_process_funding_rate_uses_midpoint_and_credits_short_position(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let account_id = AccountId::from("BINANCE-001");
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let mut cache = Cache::default();
    pre_populate_margin_account_with_balance(&mut cache, "BINANCE-001", Money::from("1000 USDT"));
    cache.add_instrument(instrument.clone()).unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(crypto_perpetual_ethusdt.id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-001")),
        None,
        Some(Price::from("1000.00")),
        Some(Quantity::from("1.000")),
        None,
        Some(Money::from("0 USDT")),
        Some(UnixNanos::from(1)),
        Some(account_id),
    );
    let position = Position::new(&instrument, fill.into());
    let position_id = position.id;
    cache.add_position(&position, OmsType::Netting).unwrap();

    let cache = Rc::new(RefCell::new(cache));
    let (account_handler, account_saver) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), account_handler);
    let exchange = build_exchange_with_options(
        Venue::new("BINANCE"),
        AccountType::Margin,
        false,
        false,
        cache.clone(),
    );
    exchange.borrow_mut().add_instrument(instrument).unwrap();
    exchange
        .borrow_mut()
        .process_order_book_delta(OrderBookDelta::new(
            crypto_perpetual_ethusdt.id,
            BookAction::Add,
            BookOrder::new(
                OrderSide::Buy,
                Price::from("999.00"),
                Quantity::from("1.000"),
                1,
            ),
            0,
            0,
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();
    exchange
        .borrow_mut()
        .process_order_book_delta(OrderBookDelta::new(
            crypto_perpetual_ethusdt.id,
            BookAction::Add,
            BookOrder::new(
                OrderSide::Sell,
                Price::from("1001.00"),
                Quantity::from("1.000"),
                1,
            ),
            0,
            1,
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();

    let settlement_ns = UnixNanos::from(3);
    let scheduled = exchange
        .borrow_mut()
        .process_funding_rate(FundingRateUpdate::new(
            crypto_perpetual_ethusdt.id,
            Decimal::from_str("0.001").unwrap(),
            Some(480),
            Some(settlement_ns),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ));
    exchange
        .borrow_mut()
        .process_funding_settlement(crypto_perpetual_ethusdt.id, settlement_ns)
        .unwrap();

    let position = cache.borrow().position_owned(&position_id).unwrap();
    let account_states = account_saver.get_messages();
    let [account_state] = account_states.as_slice() else {
        panic!("expected one AccountState");
    };

    assert_eq!(scheduled.unwrap(), Some(settlement_ns));
    assert_eq!(position.realized_pnl, Some(Money::from("1 USDT")));
    assert_eq!(account_state.balances[0].total, Money::from("1001 USDT"));
}

#[rstest]
fn test_process_funding_rate_without_open_positions_emits_no_settlement(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let mut cache = Cache::default();
    pre_populate_margin_account_with_balance(&mut cache, "BINANCE-001", Money::from("1000 USDT"));
    cache.add_instrument(instrument.clone()).unwrap();
    cache
        .add_mark_price(MarkPriceUpdate::new(
            crypto_perpetual_ethusdt.id,
            Price::from("1000.00"),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();

    let cache = Rc::new(RefCell::new(cache));
    let (account_handler, account_saver) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), account_handler);
    let (position_handler, position_saver) =
        get_typed_message_saving_handler::<PositionEvent>(None);
    msgbus::subscribe_position_events("events.position.*".into(), position_handler, None);
    let (settlement_handler, settlement_saver) = get_any_saving_handler::<FundingSettlement>(None);
    msgbus::subscribe_any(
        "events.funding_settlements.*".into(),
        settlement_handler,
        None,
    );

    let exchange = build_exchange_with_options(
        Venue::new("BINANCE"),
        AccountType::Margin,
        false,
        false,
        cache,
    );
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    let settlement_ns = UnixNanos::from(3);
    let scheduled = exchange
        .borrow_mut()
        .process_funding_rate(FundingRateUpdate::new(
            crypto_perpetual_ethusdt.id,
            Decimal::from_str("0.001").unwrap(),
            Some(480),
            Some(settlement_ns),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ));
    exchange
        .borrow_mut()
        .process_funding_settlement(crypto_perpetual_ethusdt.id, settlement_ns)
        .unwrap();

    assert_eq!(scheduled.unwrap(), Some(settlement_ns));
    assert!(account_saver.get_messages().is_empty());
    assert!(position_saver.get_messages().is_empty());
    assert!(settlement_saver.get_messages().is_empty());
}

#[rstest]
fn test_process_funding_rate_does_not_double_settle_boundary_update(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let account_id = AccountId::from("BINANCE-001");
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let mut cache = Cache::default();
    pre_populate_margin_account_with_balance(&mut cache, "BINANCE-001", Money::from("1000 USDT"));
    cache.add_instrument(instrument.clone()).unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(crypto_perpetual_ethusdt.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-001")),
        None,
        Some(Price::from("1000.00")),
        Some(Quantity::from("1.000")),
        None,
        Some(Money::from("0 USDT")),
        Some(UnixNanos::from(1)),
        Some(account_id),
    );
    let position = Position::new(&instrument, fill.into());
    let position_id = position.id;
    cache.add_position(&position, OmsType::Netting).unwrap();
    cache
        .add_mark_price(MarkPriceUpdate::new(
            crypto_perpetual_ethusdt.id,
            Price::from("1000.00"),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();

    let cache = Rc::new(RefCell::new(cache));
    let (account_handler, account_saver) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), account_handler);
    let exchange = build_exchange_with_options(
        Venue::new("BINANCE"),
        AccountType::Margin,
        false,
        false,
        cache.clone(),
    );
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    let settlement_ns = UnixNanos::from(3);
    let scheduled = exchange
        .borrow_mut()
        .process_funding_rate(FundingRateUpdate::new(
            crypto_perpetual_ethusdt.id,
            Decimal::from_str("0.001").unwrap(),
            Some(480),
            Some(settlement_ns),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ));
    exchange.borrow().set_clock_time(settlement_ns);
    exchange
        .borrow_mut()
        .process_funding_settlement(crypto_perpetual_ethusdt.id, settlement_ns)
        .unwrap();
    let immediate = exchange
        .borrow_mut()
        .process_funding_rate(FundingRateUpdate::new(
            crypto_perpetual_ethusdt.id,
            Decimal::from_str("0.002").unwrap(),
            Some(480),
            Some(settlement_ns),
            settlement_ns,
            settlement_ns,
        ));

    let position = cache.borrow().position_owned(&position_id).unwrap();
    let account_states = account_saver.get_messages();

    assert_eq!(scheduled.unwrap(), Some(settlement_ns));
    assert_eq!(immediate.unwrap(), None);
    assert_eq!(account_states.len(), 1);
    assert_eq!(position.realized_pnl, Some(Money::from("-1 USDT")));
    assert_eq!(account_states[0].balances[0].total, Money::from("999 USDT"));
}

#[rstest]
fn test_process_funding_rate_settles_only_on_interval_boundary(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let account_id = AccountId::from("BINANCE-001");
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let mut cache = Cache::default();
    pre_populate_margin_account_with_balance(&mut cache, "BINANCE-001", Money::from("1000 USDT"));
    cache.add_instrument(instrument.clone()).unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(crypto_perpetual_ethusdt.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-001")),
        None,
        Some(Price::from("1000.00")),
        Some(Quantity::from("1.000")),
        None,
        Some(Money::from("0 USDT")),
        Some(UnixNanos::from(1)),
        Some(account_id),
    );
    let position = Position::new(&instrument, fill.into());
    let position_id = position.id;
    cache.add_position(&position, OmsType::Netting).unwrap();
    cache
        .add_mark_price(MarkPriceUpdate::new(
            crypto_perpetual_ethusdt.id,
            Price::from("1000.00"),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();

    let cache = Rc::new(RefCell::new(cache));
    let (account_handler, account_saver) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), account_handler);
    let exchange = build_exchange_with_options(
        Venue::new("BINANCE"),
        AccountType::Margin,
        false,
        false,
        cache.clone(),
    );
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    let off_boundary_ns = UnixNanos::from(60_000_000_001);
    exchange
        .borrow_mut()
        .process_funding_rate(FundingRateUpdate::new(
            crypto_perpetual_ethusdt.id,
            Decimal::from_str("0.001").unwrap(),
            Some(1),
            None,
            off_boundary_ns,
            off_boundary_ns,
        ))
        .unwrap();
    assert!(account_saver.get_messages().is_empty());

    let boundary_ns = UnixNanos::from(120_000_000_000);
    exchange.borrow().set_clock_time(boundary_ns);
    exchange
        .borrow_mut()
        .process_funding_rate(FundingRateUpdate::new(
            crypto_perpetual_ethusdt.id,
            Decimal::from_str("0.001").unwrap(),
            Some(1),
            None,
            boundary_ns,
            boundary_ns,
        ))
        .unwrap();

    let position = cache.borrow().position_owned(&position_id).unwrap();
    let account_states = account_saver.get_messages();

    assert_eq!(account_states.len(), 1);
    assert_eq!(position.realized_pnl, Some(Money::from("-1 USDT")));
    assert_eq!(account_states[0].balances[0].total, Money::from("999 USDT"));
}

fn build_exchange_with_frozen_account(
    venue: Venue,
    account_type: AccountType,
    frozen_account: bool,
    cache: Rc<RefCell<Cache>>,
) -> Rc<RefCell<SimulatedExchange>> {
    build_exchange_with_options(venue, account_type, frozen_account, false, cache)
}

fn build_exchange_with_options(
    venue: Venue,
    account_type: AccountType,
    frozen_account: bool,
    allow_cash_borrowing: bool,
    cache: Rc<RefCell<Cache>>,
) -> Rc<RefCell<SimulatedExchange>> {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let config = SimulatedVenueConfig::builder()
        .venue(venue)
        .oms_type(OmsType::Netting)
        .account_type(account_type)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec![Money::new(1000.0, Currency::USD())])
        .default_leverage(Decimal::ONE)
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .defer_option_settlement(false)
        .frozen_account(frozen_account)
        .allow_cash_borrowing(allow_cash_borrowing)
        .build()
        .unwrap();
    let exchange = Rc::new(RefCell::new(
        SimulatedExchange::new(config, cache.clone(), clock.clone()).unwrap(),
    ));
    let exec_client = BacktestExecutionClient::new(
        TraderId::test_default(),
        AccountId::from(format!("{venue}-001").as_str()),
        &exchange,
        cache,
        clock,
        None,
        Some(frozen_account),
    );
    exchange.borrow_mut().register_client(Rc::new(exec_client));
    exchange
}

fn pre_populate_margin_account(cache: &mut Cache, account_id: &str) {
    pre_populate_margin_account_with_balance(cache, account_id, Money::from("1000 USD"));
}

fn pre_populate_margin_account_with_balance(cache: &mut Cache, account_id: &str, balance: Money) {
    let margin_account = MarginAccount::new(
        AccountState::new(
            AccountId::from(account_id),
            AccountType::Margin,
            vec![AccountBalance::new(
                balance,
                Money::zero(balance.currency),
                balance,
            )],
            vec![],
            false,
            UUID4::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        ),
        false,
    );
    cache
        .add_account(AccountAny::Margin(margin_account))
        .unwrap();
    cache.build_index();
}

#[rstest]
fn test_initialize_account_enables_calculate_account_state() {
    let mut cache = Cache::default();
    let (handler, _saving_handler) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), handler);
    pre_populate_margin_account(&mut cache, "SIM-001");

    let cache = Rc::new(RefCell::new(cache));
    let exchange = build_exchange_with_frozen_account(
        Venue::new("SIM"),
        AccountType::Margin,
        false,
        cache.clone(),
    );
    exchange.borrow_mut().initialize_account();

    let cache_ref = cache.borrow();
    let account = cache_ref.account(&AccountId::from("SIM-001")).unwrap();
    match &*account {
        AccountAny::Margin(margin) => {
            assert!(margin.base.calculate_account_state);
        }
        _ => panic!("expected margin account"),
    }
}

fn pre_populate_cash_account(cache: &mut Cache, account_id: &str) {
    let cash_account = CashAccount::new(
        AccountState::new(
            AccountId::from(account_id),
            AccountType::Cash,
            vec![AccountBalance::new(
                Money::from("1000 USD"),
                Money::from("0 USD"),
                Money::from("1000 USD"),
            )],
            vec![],
            false,
            UUID4::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        ),
        false,
        false,
    );
    cache.add_account(AccountAny::Cash(cash_account)).unwrap();
    cache.build_index();
}

#[rstest]
fn test_initialize_account_applies_allow_cash_borrowing() {
    let mut cache = Cache::default();
    let (handler, _saving_handler) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), handler);
    pre_populate_cash_account(&mut cache, "SIM-001");

    let cache = Rc::new(RefCell::new(cache));
    let exchange = build_exchange_with_options(
        Venue::new("SIM"),
        AccountType::Cash,
        false,
        true,
        cache.clone(),
    );
    exchange.borrow_mut().initialize_account();

    let cache_ref = cache.borrow();
    let account = cache_ref.account(&AccountId::from("SIM-001")).unwrap();
    match &*account {
        AccountAny::Cash(cash) => {
            assert!(cash.base.calculate_account_state);
            assert!(cash.allow_borrowing);
        }
        _ => panic!("expected cash account"),
    }
}

#[rstest]
fn test_initialize_account_frozen_disables_calculate_account_state() {
    let mut cache = Cache::default();
    let (handler, _saving_handler) = get_typed_message_saving_handler::<AccountState>(None);
    msgbus::register_account_state_endpoint("Portfolio.update_account".into(), handler);
    pre_populate_margin_account(&mut cache, "SIM-001");

    let cache = Rc::new(RefCell::new(cache));
    let exchange = build_exchange_with_frozen_account(
        Venue::new("SIM"),
        AccountType::Margin,
        true,
        cache.clone(),
    );
    exchange.borrow_mut().initialize_account();

    let cache_ref = cache.borrow();
    let account = cache_ref.account(&AccountId::from("SIM-001")).unwrap();
    match &*account {
        AccountAny::Margin(margin) => {
            assert!(!margin.base.calculate_account_state);
        }
        _ => panic!("expected margin account"),
    }
}

#[rstest]
fn test_inflight_commands_process_fifo_for_same_timestamp(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let (handler, saving_handler) = get_typed_into_message_saving_handler::<OrderEventAny>(None);
    msgbus::register_order_event_endpoint(MessagingSwitchboard::exec_engine_process(), handler);

    let latency_model = StaticLatencyModel::new(
        DurationNanos::default(),
        DurationNanos::default(),
        DurationNanos::default(),
        DurationNanos::default(),
    );
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L2_MBP,
        None,
    );
    exchange
        .borrow_mut()
        .set_latency_model(LatencyModelHandle::new(latency_model));
    exchange
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt))
        .unwrap();

    let account_id = AccountId::test_default();
    let (order1, cmd1) = create_submit_order_command(UnixNanos::from(100), "O-1");
    let (order2, cmd2) = create_submit_order_command(UnixNanos::from(100), "O-2");
    exchange
        .borrow()
        .cache()
        .borrow_mut()
        .add_order(order1.clone(), None, None, false)
        .unwrap();
    exchange
        .borrow()
        .cache()
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order1, account_id))
        .unwrap();
    exchange
        .borrow()
        .cache()
        .borrow_mut()
        .add_order(order2.clone(), None, None, false)
        .unwrap();
    exchange
        .borrow()
        .cache()
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order2, account_id))
        .unwrap();

    exchange.borrow_mut().send(cmd1);
    exchange.borrow_mut().send(cmd2);
    exchange.borrow_mut().process(UnixNanos::from(100));

    let accepted_order_ids = saving_handler
        .get_messages()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Accepted(accepted) => Some(accepted.client_order_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        accepted_order_ids,
        vec![ClientOrderId::new("O-1"), ClientOrderId::new("O-2")]
    );
}

#[rstest]
fn test_due_inflight_commands_drain_after_queued_commands(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let (handler, saving_handler) = get_typed_into_message_saving_handler::<OrderEventAny>(None);
    msgbus::register_order_event_endpoint(MessagingSwitchboard::exec_engine_process(), handler);

    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L2_MBP,
        None,
    );
    exchange
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt))
        .unwrap();

    let account_id = AccountId::test_default();
    let (queued_order, queued_cmd) = create_submit_order_command(UnixNanos::from(100), "O-QUEUED");
    let (inflight_order, inflight_cmd) =
        create_submit_order_command(UnixNanos::from(100), "O-INFLIGHT");

    exchange
        .borrow()
        .cache()
        .borrow_mut()
        .add_order(queued_order.clone(), None, None, false)
        .unwrap();
    exchange
        .borrow()
        .cache()
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&queued_order, account_id))
        .unwrap();
    exchange
        .borrow()
        .cache()
        .borrow_mut()
        .add_order(inflight_order.clone(), None, None, false)
        .unwrap();
    exchange
        .borrow()
        .cache()
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&inflight_order, account_id))
        .unwrap();

    exchange.borrow_mut().send(queued_cmd);
    exchange
        .borrow_mut()
        .set_latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
            DurationNanos::default(),
            DurationNanos::default(),
            DurationNanos::default(),
            DurationNanos::default(),
        )));
    exchange.borrow_mut().send(inflight_cmd);
    exchange.borrow_mut().process(UnixNanos::from(100));

    let messages = saving_handler.get_messages();
    let accepted = messages
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Accepted(accepted) => Some(accepted),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        accepted
            .iter()
            .map(|event| event.client_order_id)
            .collect::<Vec<_>>(),
        vec![
            ClientOrderId::new("O-QUEUED"),
            ClientOrderId::new("O-INFLIGHT")
        ]
    );
    assert_eq!(
        accepted
            .iter()
            .map(|event| (event.ts_event, event.ts_init))
            .collect::<Vec<_>>(),
        vec![
            (UnixNanos::from(100), UnixNanos::from(100)),
            (UnixNanos::from(100), UnixNanos::from(100))
        ]
    );
}

#[rstest]
fn test_max_inflight_command_ts_empty() {
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L2_MBP,
        None,
    );
    assert_eq!(exchange.borrow().max_inflight_command_ts(), None);
}

#[rstest]
fn test_max_inflight_command_ts_single_entry() {
    let latency_model = StaticLatencyModel::new(
        DurationNanos::default(),
        DurationNanos::new(50),
        DurationNanos::default(),
        DurationNanos::default(),
    );
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L2_MBP,
        None,
    );
    exchange
        .borrow_mut()
        .set_latency_model(LatencyModelHandle::new(latency_model));
    let (_, cmd) = create_submit_order_command(UnixNanos::from(100), "O-1");
    exchange.borrow_mut().send(cmd);

    assert_eq!(
        exchange.borrow().max_inflight_command_ts(),
        Some(UnixNanos::from(150))
    );
}

#[rstest]
fn test_max_inflight_command_ts_returns_global_max_across_entries() {
    let latency_model = StaticLatencyModel::new(
        DurationNanos::default(),
        DurationNanos::default(),
        DurationNanos::default(),
        DurationNanos::default(),
    );
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L2_MBP,
        None,
    );
    exchange
        .borrow_mut()
        .set_latency_model(LatencyModelHandle::new(latency_model));
    let (_, cmd1) = create_submit_order_command(UnixNanos::from(50), "O-1");
    let (_, cmd2) = create_submit_order_command(UnixNanos::from(200), "O-2");
    let (_, cmd3) = create_submit_order_command(UnixNanos::from(100), "O-3");

    exchange.borrow_mut().send(cmd1);
    exchange.borrow_mut().send(cmd2);
    exchange.borrow_mut().send(cmd3);

    assert_eq!(
        exchange.borrow().max_inflight_command_ts(),
        Some(UnixNanos::from(200))
    );
}

#[rstest]
fn test_max_inflight_command_ts_ignores_counter_for_same_timestamp() {
    let latency_model = StaticLatencyModel::new(
        DurationNanos::default(),
        DurationNanos::default(),
        DurationNanos::default(),
        DurationNanos::default(),
    );
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L2_MBP,
        None,
    );
    exchange
        .borrow_mut()
        .set_latency_model(LatencyModelHandle::new(latency_model));
    let (_, cmd1) = create_submit_order_command(UnixNanos::from(100), "O-1");
    let (_, cmd2) = create_submit_order_command(UnixNanos::from(100), "O-2");

    exchange.borrow_mut().send(cmd1);
    exchange.borrow_mut().send(cmd2);

    assert_eq!(
        exchange.borrow().max_inflight_command_ts(),
        Some(UnixNanos::from(100))
    );
}

#[rstest]
fn test_process_without_latency_model(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L2_MBP,
        None,
    );

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    let (order1, command1) = create_submit_order_command(UnixNanos::from(100), "O-1");
    let (order2, command2) = create_submit_order_command(UnixNanos::from(200), "O-2");

    exchange
        .borrow()
        .cache()
        .borrow_mut()
        .add_order(order1, None, None, false)
        .unwrap();
    exchange
        .borrow()
        .cache()
        .borrow_mut()
        .add_order(order2, None, None, false)
        .unwrap();

    exchange.borrow_mut().send(command1);
    exchange.borrow_mut().send(command2);

    assert!(exchange.borrow().has_pending_commands(UnixNanos::from(0)));

    exchange.borrow_mut().process(UnixNanos::from(300));
    assert!(!exchange.borrow().has_pending_commands(UnixNanos::from(300)));
}

#[rstest]
fn test_modify_submitted_order_generates_updated_event(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let (handler, saving_handler) = get_typed_into_message_saving_handler::<OrderEventAny>(None);
    msgbus::register_order_event_endpoint(MessagingSwitchboard::exec_engine_process(), handler);

    let cache = Rc::new(RefCell::new(Cache::default()));
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L2_MBP,
        Some(cache.clone()),
    );
    exchange
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(
            crypto_perpetual_ethusdt.clone(),
        ))
        .unwrap();

    let account_id = AccountId::test_default();
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(crypto_perpetual_ethusdt.id)
        .client_order_id(ClientOrderId::from("O-SUBMITTED-MODIFY"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("1000.00"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();
    order = cache
        .borrow()
        .order(&order.client_order_id())
        .map(|order| order.clone())
        .unwrap();

    let command = ModifyOrder::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        crypto_perpetual_ethusdt.id,
        order.client_order_id(),
        None,
        Some(Quantity::from("2.000")),
        None,
        None,
        UUID4::new(),
        UnixNanos::from(1),
        None,
        None,
        None,
    );
    exchange
        .borrow_mut()
        .send(TradingCommand::ModifyOrder(command));
    exchange.borrow_mut().process(UnixNanos::from(1));

    let messages = saving_handler.get_messages();
    assert_eq!(messages.len(), 1);
    let updated = match &messages[0] {
        OrderEventAny::Updated(updated) => updated,
        event => panic!("Expected OrderUpdated event, received {event:?}"),
    };
    assert_eq!(updated.client_order_id, order.client_order_id());
    assert_eq!(updated.quantity, Quantity::from("2.000"));
    assert_eq!(updated.price, Some(Price::from("1000.00")));
    assert_eq!(updated.trigger_price, None);
    assert_eq!(updated.ts_event, UnixNanos::from(1));
    assert_eq!(updated.ts_init, UnixNanos::from(1));
}

#[rstest]
fn test_modify_pending_update_from_submitted_order_generates_updated_event(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let (handler, saving_handler) = get_typed_into_message_saving_handler::<OrderEventAny>(None);
    msgbus::register_order_event_endpoint(MessagingSwitchboard::exec_engine_process(), handler);

    let cache = Rc::new(RefCell::new(Cache::default()));
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L2_MBP,
        Some(cache.clone()),
    );
    exchange
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(
            crypto_perpetual_ethusdt.clone(),
        ))
        .unwrap();

    let account_id = AccountId::test_default();
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(crypto_perpetual_ethusdt.id)
        .client_order_id(ClientOrderId::from("O-PENDING-SUBMITTED-MODIFY"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("1000.00"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();

    let pending_update = OrderEventAny::PendingUpdate(
        OrderPendingUpdateSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .account_id(account_id)
            .build(),
    );
    cache.borrow_mut().update_order(&pending_update).unwrap();
    order = cache
        .borrow()
        .order(&order.client_order_id())
        .map(|order| order.clone())
        .unwrap();
    assert_eq!(order.status(), OrderStatus::PendingUpdate);
    assert_eq!(order.previous_status(), Some(OrderStatus::Submitted));

    let command = ModifyOrder::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        crypto_perpetual_ethusdt.id,
        order.client_order_id(),
        None,
        Some(Quantity::from("3.000")),
        Some(Price::from("998.00")),
        None,
        UUID4::new(),
        UnixNanos::from(1),
        None,
        None,
        None,
    );
    exchange
        .borrow_mut()
        .send(TradingCommand::ModifyOrder(command));
    exchange.borrow_mut().process(UnixNanos::from(1));

    let messages = saving_handler.get_messages();
    assert_eq!(messages.len(), 1);
    let updated = match &messages[0] {
        OrderEventAny::Updated(updated) => updated,
        event => panic!("Expected OrderUpdated event, received {event:?}"),
    };
    assert_eq!(updated.client_order_id, order.client_order_id());
    assert_eq!(updated.quantity, Quantity::from("3.000"));
    assert_eq!(updated.price, Some(Price::from("998.00")));
    assert_eq!(updated.trigger_price, None);
}

#[rstest]
fn test_modify_accepted_order_routes_to_matching_engine(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let (handler, saving_handler) = get_typed_into_message_saving_handler::<OrderEventAny>(None);
    msgbus::register_order_event_endpoint(MessagingSwitchboard::exec_engine_process(), handler);

    let cache = Rc::new(RefCell::new(Cache::default()));
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L2_MBP,
        Some(cache.clone()),
    );
    exchange
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(
            crypto_perpetual_ethusdt.clone(),
        ))
        .unwrap();

    let account_id = AccountId::test_default();
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(crypto_perpetual_ethusdt.id)
        .client_order_id(ClientOrderId::from("O-ACCEPTED-MODIFY"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("1000.00"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();

    let submit = SubmitOrder::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        crypto_perpetual_ethusdt.id,
        order.client_order_id(),
        order.init_event().clone(),
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::from(1),
        None,
        None,
    );
    exchange
        .borrow_mut()
        .send(TradingCommand::SubmitOrder(submit));
    exchange.borrow_mut().process(UnixNanos::from(1));

    let accepted = saving_handler
        .get_messages()
        .into_iter()
        .find_map(|event| match event {
            OrderEventAny::Accepted(accepted) => Some(OrderEventAny::Accepted(accepted)),
            _ => None,
        })
        .unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();
    saving_handler.clear();

    order = cache
        .borrow()
        .order(&order.client_order_id())
        .map(|order| order.clone())
        .unwrap();
    assert_eq!(order.status(), OrderStatus::Accepted);

    let command = ModifyOrder::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        crypto_perpetual_ethusdt.id,
        order.client_order_id(),
        order.venue_order_id(),
        Some(Quantity::from("2.000")),
        Some(Price::from("999.00")),
        None,
        UUID4::new(),
        UnixNanos::from(2),
        None,
        None,
        None,
    );
    exchange
        .borrow_mut()
        .send(TradingCommand::ModifyOrder(command));
    exchange.borrow_mut().process(UnixNanos::from(2));

    let messages = saving_handler.get_messages();
    assert_eq!(messages.len(), 1);
    let updated = match &messages[0] {
        OrderEventAny::Updated(updated) => updated,
        event => panic!("Expected OrderUpdated event, received {event:?}"),
    };
    assert_eq!(updated.client_order_id, order.client_order_id());
    assert_eq!(updated.quantity, Quantity::from("2.000"));
    assert_eq!(updated.price, Some(Price::from("999.00")));
    assert_eq!(updated.trigger_price, None);
}

#[rstest]
fn test_modify_pending_update_from_accepted_order_routes_to_matching_engine(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let (handler, saving_handler) = get_typed_into_message_saving_handler::<OrderEventAny>(None);
    msgbus::register_order_event_endpoint(MessagingSwitchboard::exec_engine_process(), handler);

    let cache = Rc::new(RefCell::new(Cache::default()));
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L2_MBP,
        Some(cache.clone()),
    );
    exchange
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(
            crypto_perpetual_ethusdt.clone(),
        ))
        .unwrap();

    let account_id = AccountId::test_default();
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(crypto_perpetual_ethusdt.id)
        .client_order_id(ClientOrderId::from("O-PENDING-ACCEPTED-MODIFY"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("1000.00"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();

    let submit = SubmitOrder::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        crypto_perpetual_ethusdt.id,
        order.client_order_id(),
        order.init_event().clone(),
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::from(1),
        None,
        None,
    );
    exchange
        .borrow_mut()
        .send(TradingCommand::SubmitOrder(submit));
    exchange.borrow_mut().process(UnixNanos::from(1));

    let accepted = saving_handler
        .get_messages()
        .into_iter()
        .find_map(|event| match event {
            OrderEventAny::Accepted(accepted) => Some(OrderEventAny::Accepted(accepted)),
            _ => None,
        })
        .unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();
    saving_handler.clear();
    order = cache
        .borrow()
        .order(&order.client_order_id())
        .map(|order| order.clone())
        .unwrap();

    let pending_update = OrderEventAny::PendingUpdate(
        OrderPendingUpdateSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .account_id(account_id)
            .maybe_venue_order_id(order.venue_order_id())
            .build(),
    );
    cache.borrow_mut().update_order(&pending_update).unwrap();
    order = cache
        .borrow()
        .order(&order.client_order_id())
        .map(|order| order.clone())
        .unwrap();
    assert_eq!(order.status(), OrderStatus::PendingUpdate);
    assert_eq!(order.previous_status(), Some(OrderStatus::Accepted));

    let command = ModifyOrder::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        crypto_perpetual_ethusdt.id,
        order.client_order_id(),
        order.venue_order_id(),
        Some(Quantity::from("2.000")),
        Some(Price::from("999.00")),
        None,
        UUID4::new(),
        UnixNanos::from(2),
        None,
        None,
        None,
    );
    exchange
        .borrow_mut()
        .send(TradingCommand::ModifyOrder(command));
    exchange.borrow_mut().process(UnixNanos::from(2));

    let messages = saving_handler.get_messages();
    assert_eq!(messages.len(), 1);
    let updated = match &messages[0] {
        OrderEventAny::Updated(updated) => updated,
        event => panic!("Expected OrderUpdated event, received {event:?}"),
    };
    assert_eq!(updated.client_order_id, order.client_order_id());
    assert_eq!(updated.quantity, Quantity::from("2.000"));
    assert_eq!(updated.price, Some(Price::from("999.00")));
    assert_eq!(updated.trigger_price, None);
}

#[rstest]
fn test_process_with_latency_model(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let (handler, saving_handler) = get_typed_into_message_saving_handler::<OrderEventAny>(None);
    msgbus::register_order_event_endpoint(MessagingSwitchboard::exec_engine_process(), handler);

    // StaticLatencyModel adds base_latency to each operation latency
    // base=100, insert=200 -> effective insert latency = 300
    let latency_model = StaticLatencyModel::new(
        DurationNanos::new(100),
        DurationNanos::new(200),
        DurationNanos::new(300),
        DurationNanos::new(100),
    );
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L2_MBP,
        None,
    );
    exchange
        .borrow_mut()
        .set_latency_model(LatencyModelHandle::new(latency_model));

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    let account_id = AccountId::test_default();
    let (order1, command1) = create_submit_order_command(UnixNanos::from(100), "O-1");
    let (order2, command2) = create_submit_order_command(UnixNanos::from(150), "O-2");

    exchange
        .borrow()
        .cache()
        .borrow_mut()
        .add_order(order1.clone(), None, None, false)
        .unwrap();
    exchange
        .borrow()
        .cache()
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order1, account_id))
        .unwrap();
    exchange
        .borrow()
        .cache()
        .borrow_mut()
        .add_order(order2.clone(), None, None, false)
        .unwrap();
    exchange
        .borrow()
        .cache()
        .borrow_mut()
        .update_order(&TestOrderEventStubs::submitted(&order2, account_id))
        .unwrap();

    exchange.borrow_mut().send(command1);
    exchange.borrow_mut().send(command2);

    assert!(!exchange.borrow().has_pending_commands(UnixNanos::from(399)));
    assert!(exchange.borrow().has_pending_commands(UnixNanos::from(400)));
    assert_eq!(
        exchange.borrow().max_inflight_command_ts(),
        Some(UnixNanos::from(450))
    );

    exchange.borrow_mut().process(UnixNanos::from(420));
    let accepted_order_ids = saving_handler
        .get_messages()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Accepted(accepted) => Some(accepted.client_order_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(accepted_order_ids, vec![ClientOrderId::new("O-1")]);
    assert!(!exchange.borrow().has_pending_commands(UnixNanos::from(420)));
    assert!(exchange.borrow().has_pending_commands(UnixNanos::from(450)));
    assert_eq!(
        exchange.borrow().max_inflight_command_ts(),
        Some(UnixNanos::from(450))
    );
}

#[rstest]
fn test_process_iterates_matching_engines_after_commands(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L1_MBP,
        Some(cache.clone()),
    );
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("1000.00"),
        Price::from("1001.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    exchange.borrow_mut().process_quote_tick(&quote).unwrap();

    // Create a passive buy limit below the ask (should NOT fill)
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::new("O-LIMIT-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("999.00"))
        .build();

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let command = TradingCommand::SubmitOrder(SubmitOrder::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        instrument_id,
        order.client_order_id(),
        order.init_event().clone(),
        None,
        None,
        None,
        UUID4::default(),
        UnixNanos::from(1),
        None, // correlation_id
        None, // causation_id
    ));
    exchange.borrow_mut().send(command);

    exchange.borrow_mut().process(UnixNanos::from(1));

    let open_orders = exchange.borrow().get_open_orders(Some(instrument_id));
    assert_eq!(open_orders.len(), 1);
    assert_eq!(
        open_orders[0].client_order_id,
        ClientOrderId::new("O-LIMIT-1")
    );
}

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

#[derive(Default)]
struct CapturingLogger {
    messages: Mutex<Vec<(Level, String)>>,
}

impl CapturingLogger {
    fn clear(&self) {
        self.messages.lock().clear();
    }

    fn messages(&self) -> Vec<(Level, String)> {
        self.messages.lock().clone()
    }
}

impl Log for CapturingLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= Level::Warn
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            self.messages
                .lock()
                .push((record.level(), record.args().to_string()));
        }
    }

    fn flush(&self) {}
}

static CAPTURING_LOGGER: CapturingLogger = CapturingLogger {
    messages: Mutex::new(Vec::new()),
};
static CAPTURING_LOGGER_TEST_LOCK: Mutex<()> = Mutex::new(());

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
fn test_module_pre_process_called_on_quote(crypto_perpetual_ethusdt: CryptoPerpetual) {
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
fn test_module_process_not_called_by_process(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let counts = MockModuleCounts::new();
    let exchange = get_exchange_with_module(Venue::new("BINANCE"), counts.clone());
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    // process() drains commands but does not run modules
    exchange.borrow_mut().process(UnixNanos::from(100));

    assert_eq!(counts.process.get(), 0);
}

#[rstest]
fn test_module_process_called_by_process_modules(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let counts = MockModuleCounts::new();
    let exchange = get_exchange_with_module(Venue::new("BINANCE"), counts.clone());
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    exchange
        .borrow_mut()
        .process_modules(UnixNanos::from(100))
        .unwrap();

    assert_eq!(counts.process.get(), 1);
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

fn add_fx_position(
    cache: &mut Cache,
    instrument: &InstrumentAny,
    trade_id: &str,
    quantity: &str,
    price: &str,
) {
    add_fx_position_with_side(cache, instrument, trade_id, OrderSide::Buy, quantity, price);
}

fn add_fx_position_with_side(
    cache: &mut Cache,
    instrument: &InstrumentAny,
    trade_id: &str,
    side: OrderSide,
    quantity: &str,
    price: &str,
) {
    cache.add_instrument(instrument.clone()).unwrap();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(side)
        .quantity(Quantity::from(quantity))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        instrument,
        Some(TradeId::from(trade_id)),
        Some(PositionId::from(format!("P-{trade_id}").as_str())),
        Some(Price::from(price)),
        Some(Quantity::from(quantity)),
        None,
        Some(Money::zero(instrument.quote_currency())),
        Some(UnixNanos::from(1)),
        Some(AccountId::from("SIM-001")),
    );
    let position = Position::new(instrument, fill.into());
    cache.add_position(&position, OmsType::Netting).unwrap();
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

fn add_fx_quote(
    exchange: &Rc<RefCell<SimulatedExchange>>,
    cache: &Rc<RefCell<Cache>>,
    instrument_id: InstrumentId,
    bid: &str,
    ask: &str,
) {
    let quote = QuoteTick::new(
        instrument_id,
        Price::from(bid),
        Price::from(ask),
        Quantity::from("1000000"),
        Quantity::from("1000000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    cache.borrow_mut().add_quote(quote).unwrap();
    exchange.borrow_mut().process_quote_tick(&quote).unwrap();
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
    let _guard = CAPTURING_LOGGER_TEST_LOCK.lock();
    let _ = log::set_logger(&CAPTURING_LOGGER);
    log::set_max_level(LevelFilter::Warn);
    CAPTURING_LOGGER.clear();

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
    let messages = CAPTURING_LOGGER.messages();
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
    add_fx_quote(
        &exchange,
        &cache,
        xrate_instrument.id(),
        "2.00000",
        "2.00000",
    );
    let instruments =
        AHashMap::from_iter([(cfd_id, cfd), (xrate_instrument.id(), xrate_instrument)]);
    let module = CfdSwapModule::new(
        vec![CfdSwapRate::new(
            cfd_id,
            Decimal::from_str("-0.0001").unwrap(),
            Decimal::from_str("0.0002").unwrap(),
        )],
        Time::constant(17, 0, 0, 0),
        Weekday::Friday,
    );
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
        module
            .process(cfd_rollover_timestamp(2020, 1, 16), &ctx)
            .unwrap(),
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
    let _guard = CAPTURING_LOGGER_TEST_LOCK.lock();
    let _ = log::set_logger(&CAPTURING_LOGGER);
    log::set_max_level(LevelFilter::Warn);
    CAPTURING_LOGGER.clear();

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

    let messages = CAPTURING_LOGGER.messages();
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
    let _guard = CAPTURING_LOGGER_TEST_LOCK.lock();
    let _ = log::set_logger(&CAPTURING_LOGGER);
    log::set_max_level(LevelFilter::Warn);
    CAPTURING_LOGGER.clear();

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

    let messages = CAPTURING_LOGGER.messages();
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
    let _guard = CAPTURING_LOGGER_TEST_LOCK.lock();
    let _ = log::set_logger(&CAPTURING_LOGGER);
    log::set_max_level(LevelFilter::Warn);
    CAPTURING_LOGGER.clear();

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

    let messages = CAPTURING_LOGGER.messages();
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
fn test_module_reset_called_on_reset(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let counts = MockModuleCounts::new();
    let exchange = get_exchange_with_module(Venue::new("BINANCE"), counts.clone());
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    // Pre-populate account in cache so generate_fresh_account_state succeeds
    let margin_account = MarginAccount::new(
        AccountState::new(
            AccountId::test_default(),
            AccountType::Margin,
            vec![AccountBalance::new(
                Money::from("1000 USD"),
                Money::from("0 USD"),
                Money::from("1000 USD"),
            )],
            vec![],
            false,
            UUID4::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        ),
        false,
    );
    exchange
        .borrow()
        .cache()
        .borrow_mut()
        .add_account(AccountAny::Margin(margin_account))
        .unwrap();

    exchange.borrow_mut().reset().unwrap();

    assert_eq!(counts.reset.get(), 1);
}

#[rstest]
fn test_module_log_diagnostics(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let counts = MockModuleCounts::new();
    let exchange = get_exchange_with_module(Venue::new("BINANCE"), counts.clone());
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    exchange.borrow().log_diagnostics().unwrap();

    assert_eq!(counts.log_diagnostics.get(), 1);
}

#[rstest]
fn test_module_pre_process_and_process_call_order(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let counts = MockModuleCounts::new();
    let exchange = get_exchange_with_module(Venue::new("BINANCE"), counts.clone());
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    // pre_process called per data item, process_modules called separately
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
    exchange.borrow_mut().process_quote_tick(&quote).unwrap();
    exchange.borrow_mut().process(UnixNanos::from(100));
    exchange
        .borrow_mut()
        .process_modules(UnixNanos::from(100))
        .unwrap();

    assert_eq!(counts.pre_process.get(), 2);
    assert_eq!(counts.process.get(), 1);
}

#[rstest]
#[cfg(feature = "defi")]
#[case("0.00000000000000001", "0.59999999999999999")]
#[case("0.000000000000000001", "0.599999999999999999")]
fn test_oto_quantity_preserves_wei_fee_dust(#[case] fee: &str, #[case] net_qty: &str) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let mut instrument = currency_pair_btcusdt();
    instrument.base_currency.precision = 18;
    instrument.size_increment = Quantity::from("0.005000");
    let commission =
        Money::from_decimal_exact(fee.parse().unwrap(), instrument.base_currency).unwrap();
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-WEI-COMMISSION");
    let parent_id = ClientOrderId::from("O-WEI-PARENT");
    let child_id = ClientOrderId::from("O-WEI-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("0.600000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("0.600000"))
        .reduce_only(true)
        .parent_order_id(parent_id)
        .build();
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&parent, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), Some(position_id), None, false)
            .unwrap();
    }

    let mut builder = OrderFilledTestBuilder::new(&parent, &instrument);
    builder
        .trade_id(TradeId::from("T-WEI-PARENT"))
        .position_id(position_id)
        .last_qty(Quantity::from("0.600000"))
        .account_id(AccountId::from("ACCOUNT-001"))
        .commission(commission);
    let event = builder.build();
    cache.borrow_mut().update_order(&event).unwrap();

    let OrderEventAny::Filled(fill) = &event else {
        panic!("expected a fill event");
    };

    let position = Position::new_checked(&instrument, fill.clone()).unwrap();
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    let actions = manager.handle_event(&event);

    assert_eq!(actions.len(), 2);
    assert!(matches!(
        &actions[0],
        OrderManagerAction::ModifyLocalQuantity { order, quantity }
            if order.client_order_id() == child_id && *quantity == Quantity::from("0.595000")
    ));
    assert!(matches!(
        &actions[1],
        OrderManagerAction::SubmitToRisk(command)
            if command.client_order_id == child_id && command.position_id == Some(position_id)
    ));
    assert_eq!(
        cache.borrow().position(&position_id).unwrap().quantity,
        Quantity::from(net_qty)
    );
}

// The first order fills on receipt, in part or in full, before the exchange receives the second. An
// OCO fill cancels the second, and an OUO fill in part leaves it half of its size to fill
#[rstest]
#[case::oco_in_part(
    ContingencyType::Oco,
    ("0.500", OrderStatus::PartiallyFilled),
    ("0.000", OrderStatus::Canceled),
    &[OrderEventType::Canceled]
)]
#[case::oco_in_full(
    ContingencyType::Oco,
    ("1.000", OrderStatus::Filled),
    ("0.000", OrderStatus::Canceled),
    &[OrderEventType::Canceled]
)]
#[case::ouo_in_part(
    ContingencyType::Ouo,
    ("0.500", OrderStatus::Canceled),
    ("0.500", OrderStatus::Filled),
    &[OrderEventType::Updated, OrderEventType::Accepted, OrderEventType::Filled]
)]
fn test_order_is_received_as_first_fill_of_its_list_left_it(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] contingency: ContingencyType,
    #[case] first_expected: (&str, OrderStatus),
    #[case] second_expected: (&str, OrderStatus),
    #[case] second_events: &[OrderEventType],
    #[values(false, true)] cross_instrument: bool,
) {
    let (first_filled, first_status) = first_expected;
    let (second_filled, second_status) = second_expected;
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L1_MBP,
        None,
    );
    let cache = exchange.borrow().cache().clone();
    let events = capture_order_events(cache.clone(), false);

    let other = CryptoPerpetual {
        id: InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        raw_symbol: Symbol::from("BTCUSDT"),
        ..crypto_perpetual_ethusdt.clone()
    };
    let instrument_id = crypto_perpetual_ethusdt.id();
    let second_instrument_id = if cross_instrument {
        other.id()
    } else {
        instrument_id
    };

    // The other instrument quotes more than the size of either order
    for (instrument, size) in [(crypto_perpetual_ethusdt, first_filled), (other, "5.000")] {
        let quote = QuoteTick::new(
            instrument.id(),
            Price::from("999.00"),
            Price::from("999.50"),
            Quantity::from(size),
            Quantity::from(size),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );
        let mut exchange = exchange.borrow_mut();
        exchange
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();
        exchange.process_quote_tick(&quote).unwrap();
    }

    let first_id = ClientOrderId::from("O-FIRST");
    let second_id = ClientOrderId::from("O-SECOND");
    let orders = [
        (first_id, instrument_id, second_id),
        (second_id, second_instrument_id, first_id),
    ]
    .map(|(client_order_id, instrument_id, linked_id)| {
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .price(Price::from("1000.00"))
            .contingency_type(contingency)
            .linked_order_ids(vec![linked_id])
            .build()
    });

    for order in &orders {
        let submitted = TestOrderEventStubs::submitted(order, AccountId::test_default());
        let mut cache = cache.borrow_mut();
        cache.add_order(order.clone(), None, None, false).unwrap();
        cache.update_order(&submitted).unwrap();
    }

    let list = OrderList::new(
        OrderListId::from("LINKED-LIST"),
        instrument_id,
        StrategyId::test_default(),
        vec![first_id, second_id],
        UnixNanos::from(1),
    );
    let command = SubmitOrderList::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        list,
        orders
            .iter()
            .map(|order| order.init_event().clone())
            .collect(),
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::from(1),
        None,
        None,
    );
    exchange
        .borrow_mut()
        .send(TradingCommand::SubmitOrderList(command));
    exchange.borrow_mut().process(UnixNanos::from(1));

    let events: Vec<_> = events
        .borrow()
        .iter()
        .filter(|event| event.client_order_id() == second_id)
        .map(OrderEventAny::event_type)
        .collect();
    assert_eq!(events, second_events);
    let cache = cache.borrow();
    let first = cache.order(&first_id).unwrap();
    let second = cache.order(&second_id).unwrap();
    assert_eq!(first.filled_qty(), Quantity::from(first_filled));
    assert_eq!(first.status(), first_status);
    assert_eq!(second.filled_qty(), Quantity::from(second_filled));
    assert_eq!(second.status(), second_status);
}

// The fill of the second order cancels the exit on the other instrument, whose engine is told once
// the whole list is received. The third order reduces the position in between, and must not resize
// the canceled exit
#[rstest]
fn test_exit_ended_by_linked_fill_is_not_resized_by_later_order_of_list(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[values(false, true)] deferred: bool,
) {
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L1_MBP,
        None,
    );
    let cache = exchange.borrow().cache().clone();
    let events = capture_order_events(cache.clone(), deferred);

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let other = InstrumentAny::CryptoPerpetual(CryptoPerpetual {
        id: InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        raw_symbol: Symbol::from("BTCUSDT"),
        ..crypto_perpetual_ethusdt
    });

    for instrument in [&instrument, &other] {
        let quote = QuoteTick::new(
            instrument.id(),
            Price::from("999.00"),
            Price::from("999.50"),
            Quantity::from("5.000"),
            Quantity::from("5.000"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );
        let mut exchange = exchange.borrow_mut();
        exchange.add_instrument(instrument.clone()).unwrap();
        exchange.process_quote_tick(&quote).unwrap();
    }

    let entry = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(other.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2.000"))
        .build();
    let position_id = PositionId::new(format!("{}-{}", other.id(), entry.strategy_id()));
    let fill = TestOrderEventStubs::filled(
        &entry,
        &other,
        None,
        Some(position_id),
        Some(Price::from("999.50")),
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    cache
        .borrow_mut()
        .add_position(&Position::new(&other, fill.into()), OmsType::Netting)
        .unwrap();

    let [exit_id, linked_id, reducing_id] =
        ["O-EXIT", "O-LINKED", "O-REDUCING"].map(ClientOrderId::from);
    let orders = [
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(other.id())
            .client_order_id(exit_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("2.000"))
            .price(Price::from("1100.00"))
            .reduce_only(true)
            .contingency_type(ContingencyType::Oco)
            .linked_order_ids(vec![linked_id])
            .build(),
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(linked_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .price(Price::from("1000.00"))
            .contingency_type(ContingencyType::Oco)
            .linked_order_ids(vec![exit_id])
            .build(),
        OrderTestBuilder::new(OrderType::Market)
            .instrument_id(other.id())
            .client_order_id(reducing_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.000"))
            .build(),
    ];

    for order in &orders {
        let submitted = TestOrderEventStubs::submitted(order, AccountId::test_default());
        let mut cache = cache.borrow_mut();
        cache.add_order(order.clone(), None, None, false).unwrap();
        cache.update_order(&submitted).unwrap();
    }

    let list = OrderList::new(
        OrderListId::from("LINKED-LIST"),
        other.id(),
        StrategyId::test_default(),
        vec![exit_id, linked_id, reducing_id],
        UnixNanos::from(1),
    );
    let command = SubmitOrderList::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        list,
        orders
            .iter()
            .map(|order| order.init_event().clone())
            .collect(),
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::from(1),
        None,
        None,
    );
    exchange
        .borrow_mut()
        .send(TradingCommand::SubmitOrderList(command));
    exchange.borrow_mut().process(UnixNanos::from(1));

    let events = events.borrow();
    let sent: Vec<_> = events
        .iter()
        .map(|event| (event.client_order_id(), event.event_type()))
        .collect();
    assert_eq!(
        sent,
        vec![
            (exit_id, OrderEventType::Accepted),
            (linked_id, OrderEventType::Accepted),
            (linked_id, OrderEventType::Filled),
            (exit_id, OrderEventType::Canceled),
            (reducing_id, OrderEventType::Filled),
        ]
    );
    assert!(exchange.borrow().get_open_orders(None).is_empty());

    if deferred {
        for event in events.iter() {
            cache.borrow_mut().update_order(event).unwrap();
        }
    }

    let cache = cache.borrow();
    let exit = cache.order(&exit_id).unwrap();
    assert_eq!(exit.status(), OrderStatus::Canceled);
    assert_eq!(exit.quantity(), Quantity::from("2.000"));
}

#[rstest]
#[case::oco(ContingencyType::Oco, false)]
#[case::ouo(ContingencyType::Ouo, false)]
#[case::oto(ContingencyType::Oto, false)]
#[case::oto_cross_instrument(ContingencyType::Oto, true)]
fn test_contingent_fill_preserves_later_queued_submit(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] contingency: ContingencyType,
    #[case] cross_instrument: bool,
    #[values(false, true)] latency: bool,
) {
    let (handler, saving_handler) = get_typed_into_message_saving_handler::<OrderEventAny>(None);
    msgbus::register_order_event_endpoint(MessagingSwitchboard::exec_engine_process(), handler);
    let exchange = get_exchange(
        Venue::new("BINANCE"),
        AccountType::Margin,
        BookType::L1_MBP,
        None,
    );

    if latency {
        exchange
            .borrow_mut()
            .set_latency_model(LatencyModelHandle::new(StaticLatencyModel::new(
                DurationNanos::default(),
                DurationNanos::new(100),
                DurationNanos::default(),
                DurationNanos::default(),
            )));
    }

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let instrument_id = instrument.id();
    exchange.borrow_mut().add_instrument(instrument).unwrap();

    let child_instrument_id = if cross_instrument {
        let other = InstrumentAny::CryptoPerpetual(CryptoPerpetual {
            id: InstrumentId::from("BTCUSDT-PERP.BINANCE"),
            raw_symbol: Symbol::from("BTCUSDT"),
            ..crypto_perpetual_ethusdt
        });

        let id = other.id();
        exchange.borrow_mut().add_instrument(other).unwrap();
        id
    } else {
        instrument_id
    };

    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("1000.00"))
        .contingency_type(contingency)
        .linked_order_ids(vec![child_id])
        .build();
    let mut child_builder = OrderTestBuilder::new(OrderType::Limit);
    child_builder
        .instrument_id(child_instrument_id)
        .client_order_id(child_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("998.00"));

    if contingency == ContingencyType::Oto {
        child_builder.parent_order_id(parent_id);
    } else {
        child_builder
            .contingency_type(contingency)
            .linked_order_ids(vec![parent_id]);
    }

    let child = child_builder.build();
    let marker_id = ClientOrderId::from("O-MARKER");
    let marker = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .client_order_id(marker_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("997.00"))
        .build();
    let cache = exchange.borrow().cache().clone();
    for order in [&parent, &marker, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::submitted(
                order,
                AccountId::test_default(),
            ))
            .unwrap();
        exchange
            .borrow_mut()
            .send(TradingCommand::SubmitOrder(SubmitOrder::from_order(
                order,
                TraderId::test_default(),
                None,
                None,
                UUID4::default(),
                UnixNanos::from(1),
            )));
    }

    let quote = QuoteTick::new(
        instrument_id,
        Price::from("999.00"),
        Price::from("999.50"),
        Quantity::from("0.500"),
        Quantity::from("0.500"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    exchange.borrow_mut().process_quote_tick(&quote).unwrap();
    exchange.borrow_mut().process(UnixNanos::from(101));

    let events: Vec<_> = saving_handler
        .get_messages()
        .iter()
        .map(|event| match event {
            OrderEventAny::Accepted(event) => ("accepted", event.client_order_id),
            OrderEventAny::Filled(event) => ("filled", event.client_order_id),
            other => panic!("Unexpected contingent event: {other:?}"),
        })
        .collect();

    assert_eq!(
        events,
        vec![
            ("accepted", parent_id),
            ("filled", parent_id),
            ("accepted", marker_id),
            ("accepted", child_id)
        ]
    );
    assert_eq!(
        cache.borrow().order(&child_id).unwrap().quantity(),
        Quantity::from("1.000")
    );
}

#[rstest]
#[case::first_fill(false, false)]
#[case::full_fill(true, false)]
#[case::reduced_to_filled(true, true)]
fn test_cross_instrument_oto_release_uses_child_market(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] full_trigger: bool,
    #[case] reduce_to_filled: bool,
    #[values(false, true)] deferred: bool,
) {
    let parent = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());

    let child = InstrumentAny::CryptoPerpetual(CryptoPerpetual {
        id: InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        raw_symbol: Symbol::from("BTCUSDT"),
        ..crypto_perpetual_ethusdt
    });

    let mut fees = MakerTakerFeeModel::new(Decimal::new(4, 4), Decimal::new(5, 4));
    fees.set_override(
        child.id(),
        MakerTakerFeeRates::new(Decimal::new(2, 3), Decimal::new(3, 3)),
    );
    let config = SimulatedVenueConfig::builder()
        .venue(parent.id().venue)
        .oms_type(OmsType::Hedging)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1000000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(fees).into())
        .oto_full_trigger(full_trigger)
        .build()
        .unwrap();

    let exchange = get_exchange_with_config(config);
    let cache = exchange.borrow().cache().clone();
    for instrument in [&parent, &child] {
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        exchange
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
    }

    let events = capture_order_events(cache.clone(), deferred);
    let parent_id = ClientOrderId::from("OTO-ETH");
    let child_id = ClientOrderId::from("OTO-BTC");
    let entry = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(parent.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2.000"))
        .price(Price::from("1500.00"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .build();
    let exit = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(child.id())
        .client_order_id(child_id)
        .parent_order_id(parent_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("2.000"))
        .price(Price::from("1000.00"))
        .build();

    for order in [&entry, &exit] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::submitted(
                order,
                AccountId::test_default(),
            ))
            .unwrap();
        exchange
            .borrow_mut()
            .send(TradingCommand::SubmitOrder(SubmitOrder::from_order(
                order,
                TraderId::test_default(),
                None,
                None,
                UUID4::new(),
                0.into(),
            )));
    }

    exchange.borrow_mut().process(0.into());

    let parent_quote = |ts| {
        QuoteTick::new(
            parent.id(),
            Price::from("1499.00"),
            Price::from("1500.00"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            ts,
            ts,
        )
    };

    exchange
        .borrow_mut()
        .process_quote_tick(&parent_quote(1.into()))
        .unwrap();
    assert_eq!(
        events
            .borrow()
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Filled(f) if f.client_order_id == child_id))
            .count(),
        0
    );
    assert_eq!(
        exchange
            .borrow()
            .get_matching_engine(&child.id())
            .unwrap()
            .order_exists(child_id),
        !full_trigger
    );

    if reduce_to_filled {
        let pending = OrderPendingUpdateSpec::builder()
            .instrument_id(parent.id())
            .client_order_id(parent_id)
            .account_id(AccountId::test_default())
            .build();

        if deferred {
            for event in events.borrow().iter() {
                cache.borrow_mut().update_order(event).unwrap();
            }

            events.borrow_mut().clear();
        }

        cache
            .borrow_mut()
            .update_order(&OrderEventAny::PendingUpdate(pending))
            .unwrap();
        exchange
            .borrow_mut()
            .send(TradingCommand::ModifyOrder(ModifyOrder::new(
                TraderId::test_default(),
                None,
                StrategyId::test_default(),
                parent.id(),
                parent_id,
                None,
                Some(Quantity::from("1.000")),
                None,
                None,
                UUID4::new(),
                2.into(),
                None,
                None,
                None,
            )));
        exchange.borrow_mut().process(2.into());
    } else if full_trigger {
        exchange
            .borrow_mut()
            .process_quote_tick(&parent_quote(2.into()))
            .unwrap();
    }

    assert!(
        !exchange
            .borrow()
            .get_matching_engine(&parent.id())
            .unwrap()
            .order_exists(child_id)
    );
    assert!(
        exchange
            .borrow()
            .get_matching_engine(&child.id())
            .unwrap()
            .order_exists(child_id)
    );
    assert_eq!(
        events
            .borrow()
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Filled(f) if f.client_order_id == child_id))
            .count(),
        0
    );

    let child_quote = QuoteTick::new(
        child.id(),
        Price::from("30000.00"),
        Price::from("30001.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        3.into(),
        3.into(),
    );
    exchange
        .borrow_mut()
        .process_quote_tick(&child_quote)
        .unwrap();

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id == child_id => Some(fill.clone()),
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 1);
    let fill = &fills[0];
    assert_eq!(fill.instrument_id, child.id());
    assert_eq!(fill.last_px, Price::from("1000.00"));
    assert_eq!(
        fill.last_qty,
        Quantity::from(if reduce_to_filled { "1.000" } else { "2.000" })
    );
    assert_eq!(fill.position_id, Some(PositionId::from("BINANCE-2-1")));
    assert_eq!(fill.order_side, OrderSide::Sell);
    assert_eq!(fill.order_type, OrderType::Limit);
    assert_eq!(fill.currency, Currency::USDT());
    assert_eq!(
        fill.commission,
        Some(Money::from(if reduce_to_filled {
            "2 USDT"
        } else {
            "4 USDT"
        }))
    );
    assert_eq!(fill.liquidity_side, LiquiditySide::Maker);
    assert_eq!(cache.borrow().position_id(&child_id), None);
    assert!(
        !exchange
            .borrow()
            .get_matching_engine(&child.id())
            .unwrap()
            .order_exists(child_id)
    );
}

#[rstest]
#[case::list_oco((true, true, 1, 2, false), ("2.000", "0.000", [OrderStatus::Filled, OrderStatus::Canceled], 2, "4000.00", "7000.00"))]
#[case::natural_full((false, false, 1, 2, false), ("2.000", "0.000", [OrderStatus::Filled, OrderStatus::Canceled], 2, "4000.00", "7000.00"))]
#[case::natural_partial((false, false, 1, 2, false), ("1.000", "1.000", [OrderStatus::Canceled, OrderStatus::Filled], 1, "4000.00", "7000.00"))]
#[case::list_full((true, false, 1, 2, false), ("2.000", "0.000", [OrderStatus::Filled, OrderStatus::Canceled], 2, "4000.00", "7000.00"))]
#[case::list_partial((true, false, 1, 2, false), ("1.000", "1.000", [OrderStatus::Canceled, OrderStatus::Filled], 1, "4000.00", "7000.00"))]
#[case::mixed_full((false, false, 0, 2, false), ("2.000", "0.000", [OrderStatus::Filled, OrderStatus::Canceled], 2, "4000.00", "7000.00"))]
#[case::mixed_partial((false, false, 0, 2, false), ("1.000", "1.000", [OrderStatus::Canceled, OrderStatus::Filled], 1, "4000.00", "7000.00"))]
#[case::mixed_list_full((true, false, 0, 2, false), ("2.000", "0.000", [OrderStatus::Filled, OrderStatus::Canceled], 2, "4000.00", "7000.00"))]
#[case::mixed_list_partial((true, false, 0, 2, false), ("1.000", "1.000", [OrderStatus::Canceled, OrderStatus::Filled], 1, "4000.00", "7000.00"))]
#[case::resting_same_book((false, false, 1, 1, true), ("2.000", "0.000", [OrderStatus::Filled, OrderStatus::Canceled], 2, "3000.00", "3000.00"))]
fn test_cross_instrument_oto_immediate_sibling_fills(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] scenario: (bool, bool, usize, usize, bool),
    #[case] expected: (&str, &str, [OrderStatus; 2], usize, &str, &str),
    #[values(false, true)] deferred: bool,
) {
    let (list_marketable, oco, first_index, second_index, late_market) = scenario;
    let (first_qty, second_qty, statuses, canceled_index, first_px, second_px) = expected;

    let instruments = [
        InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone()),
        InstrumentAny::CryptoPerpetual(CryptoPerpetual {
            id: InstrumentId::from("BTCUSDT-PERP.BINANCE"),
            ..crypto_perpetual_ethusdt.clone()
        }),
        InstrumentAny::CryptoPerpetual(CryptoPerpetual {
            id: InstrumentId::from("SOLUSDT-PERP.BINANCE"),
            ..crypto_perpetual_ethusdt
        }),
    ];

    let config = SimulatedVenueConfig::builder()
        .venue(instruments[0].id().venue)
        .oms_type(OmsType::Hedging)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1000000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .liquidity_consumption(!late_market)
        .oto_full_trigger(true)
        .build()
        .unwrap();
    let exchange = get_exchange_with_config(config);
    let cache = exchange.borrow().cache().clone();
    for instrument in &instruments {
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        exchange
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
    }

    let events = capture_order_events(cache.clone(), deferred);
    let parent_id = ClientOrderId::from("OTO-PARENT");
    let first_id = ClientOrderId::from("OTO-FIRST");
    let second_id = ClientOrderId::from("OTO-SECOND");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instruments[0].id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2.000"))
        .price(Price::from("4001.00"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![first_id, second_id])
        .build();
    let mut orders = vec![parent];

    for (index, id, sibling, price) in [
        (first_index, first_id, second_id, "3000.00"),
        (second_index, second_id, first_id, "3000.00"),
    ] {
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        builder
            .instrument_id(instruments[index].id())
            .client_order_id(id)
            .parent_order_id(parent_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("2.000"))
            .price(Price::from(price));

        if oco {
            builder
                .contingency_type(ContingencyType::Oco)
                .linked_order_ids(vec![sibling]);
        }

        orders.push(builder.build());
    }

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::submitted(
                order,
                AccountId::test_default(),
            ))
            .unwrap();
    }

    let parent_quote = QuoteTick::new(
        instruments[0].id(),
        Price::from("4000.00"),
        Price::from("4001.00"),
        Quantity::from(first_qty),
        Quantity::from("2.000"),
        1.into(),
        1.into(),
    );

    for (index, bid, ask, qty) in [
        (1, "4000.00", "4001.00", first_qty),
        (2, "7000.00", "7001.00", "2.000"),
    ]
    .into_iter()
    .filter(|_| !late_market)
    {
        let quote = QuoteTick::new(
            instruments[index].id(),
            Price::from(bid),
            Price::from(ask),
            Quantity::from(qty),
            Quantity::from(qty),
            1.into(),
            1.into(),
        );
        exchange.borrow_mut().process_quote_tick(&quote).unwrap();
    }

    if list_marketable {
        exchange
            .borrow_mut()
            .process_quote_tick(&parent_quote)
            .unwrap();
    }

    let list = OrderList::new(
        OrderListId::from("OTO-LIST"),
        instruments[0].id(),
        StrategyId::test_default(),
        orders.iter().map(OrderAny::client_order_id).collect(),
        2.into(),
    );

    let command = SubmitOrderList::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        list,
        orders.iter().map(|o| o.init_event().clone()).collect(),
        None,
        None,
        None,
        UUID4::new(),
        2.into(),
        None,
        None,
    );
    exchange
        .borrow_mut()
        .send(TradingCommand::SubmitOrderList(command));
    exchange.borrow_mut().process(2.into());
    if !list_marketable {
        exchange
            .borrow_mut()
            .process_quote_tick(&parent_quote)
            .unwrap();
    }

    if late_market {
        let quote = QuoteTick::new(
            instruments[first_index].id(),
            Price::from("4000.00"),
            Price::from("4001.00"),
            Quantity::from("2.000"),
            Quantity::from("2.000"),
            3.into(),
            3.into(),
        );
        exchange.borrow_mut().process_quote_tick(&quote).unwrap();
    }

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id != parent_id => Some((
                fill.client_order_id,
                fill.instrument_id,
                fill.last_qty,
                fill.last_px,
            )),
            _ => None,
        })
        .collect();

    let cancels: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Canceled(cancel) => Some((cancel.client_order_id, cancel.instrument_id)),
            _ => None,
        })
        .collect();

    let expected_fills: Vec<_> = [
        (
            first_id,
            instruments[first_index].id(),
            Quantity::from(first_qty),
            Price::from(first_px),
        ),
        (
            second_id,
            instruments[second_index].id(),
            Quantity::from(second_qty),
            Price::from(second_px),
        ),
    ]
    .into_iter()
    .filter(|(_, _, qty, _)| !qty.is_zero())
    .collect();
    assert_eq!(fills, expected_fills);
    assert_eq!(
        cancels,
        vec![(
            orders[canceled_index].client_order_id(),
            orders[canceled_index].instrument_id()
        )]
    );

    if deferred {
        events
            .borrow()
            .iter()
            .try_for_each(|event| cache.borrow_mut().update_order(event).map(|_| ()))
            .unwrap();
    }

    let cache = cache.borrow();
    let first = cache.order(&first_id).unwrap();
    let second = cache.order(&second_id).unwrap();
    assert_eq!(first.filled_qty(), Quantity::from(first_qty));
    assert_eq!(second.filled_qty(), Quantity::from(second_qty));
    assert_eq!([first.status(), second.status()], statuses);
}

#[rstest]
fn test_cross_instrument_oto_prefill_cancel_retains_partial_fills(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[values(false, true)] deferred: bool,
) {
    let instruments = [
        InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone()),
        InstrumentAny::CryptoPerpetual(CryptoPerpetual {
            id: InstrumentId::from("BTCUSDT-PERP.BINANCE"),
            ..crypto_perpetual_ethusdt.clone()
        }),
        InstrumentAny::CryptoPerpetual(CryptoPerpetual {
            id: InstrumentId::from("SOLUSDT-PERP.BINANCE"),
            ..crypto_perpetual_ethusdt
        }),
    ];

    let config = SimulatedVenueConfig::builder()
        .venue(instruments[0].id().venue)
        .oms_type(OmsType::Hedging)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1000000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .liquidity_consumption(true)
        .oto_full_trigger(true)
        .build()
        .unwrap();
    let exchange = get_exchange_with_config(config);
    let cache = exchange.borrow().cache().clone();
    for instrument in &instruments {
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        exchange
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
    }

    let events = capture_order_events(cache.clone(), deferred);
    let parent_id = ClientOrderId::from("OTO-PARENT");
    let ids = [
        ClientOrderId::from("OTO-FIRST"),
        ClientOrderId::from("OTO-SECOND"),
        ClientOrderId::from("OTO-THIRD"),
    ];
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instruments[0].id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2.000"))
        .price(Price::from("1500.00"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(ids.to_vec())
        .build();
    let mut orders = vec![parent];

    for (id, index, price) in [
        (ids[0], 1, "3000.00"),
        (ids[1], 1, "3100.00"),
        (ids[2], 2, "6000.00"),
    ] {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instruments[index].id())
            .client_order_id(id)
            .parent_order_id(parent_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("2.000"))
            .price(Price::from(price))
            .build();
        orders.push(order);
    }

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::submitted(
                order,
                AccountId::test_default(),
            ))
            .unwrap();
        exchange
            .borrow_mut()
            .send(TradingCommand::SubmitOrder(SubmitOrder::from_order(
                order,
                TraderId::test_default(),
                None,
                None,
                UUID4::new(),
                0.into(),
            )));
    }

    exchange.borrow_mut().process(0.into());

    for (index, bid, ask, qty, ts) in [
        (0, "1499.00", "1500.00", "2.000", 1),
        (1, "4000.00", "4001.00", "1.000", 2),
        (1, "2000.00", "2001.00", "2.000", 3),
    ] {
        let quote = QuoteTick::new(
            instruments[index].id(),
            Price::from(bid),
            Price::from(ask),
            Quantity::from(qty),
            Quantity::from(qty),
            ts.into(),
            ts.into(),
        );
        exchange.borrow_mut().process_quote_tick(&quote).unwrap();
    }

    if deferred {
        events
            .borrow()
            .iter()
            .filter(|event| matches!(event, OrderEventAny::Accepted(_)))
            .try_for_each(|event| cache.borrow_mut().update_order(event).map(|_| ()))
            .unwrap();
    }

    let pending = OrderPendingUpdateSpec::builder()
        .instrument_id(instruments[1].id())
        .client_order_id(ids[1])
        .account_id(AccountId::test_default())
        .build();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingUpdate(pending))
        .unwrap();
    exchange
        .borrow_mut()
        .send(TradingCommand::ModifyOrder(ModifyOrder::new(
            TraderId::test_default(),
            None,
            StrategyId::test_default(),
            instruments[1].id(),
            ids[1],
            None,
            None,
            Some(Price::from("2500.00")),
            None,
            UUID4::new(),
            3.into(),
            None,
            None,
            None,
        )));
    exchange.borrow_mut().process(3.into());

    let quote = QuoteTick::new(
        instruments[1].id(),
        Price::from("4500.00"),
        Price::from("4501.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        4.into(),
        4.into(),
    );
    exchange.borrow_mut().process_quote_tick(&quote).unwrap();
    assert_eq!(
        cache.borrow().order(&ids[0]).unwrap().filled_qty(),
        Quantity::from(if deferred { "0.000" } else { "1.000" })
    );

    let quote = QuoteTick::new(
        instruments[2].id(),
        Price::from("7000.00"),
        Price::from("7001.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        5.into(),
        5.into(),
    );
    exchange.borrow_mut().process_quote_tick(&quote).unwrap();

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id != parent_id => Some((
                fill.client_order_id,
                fill.instrument_id,
                fill.last_qty,
                fill.last_px,
            )),
            _ => None,
        })
        .collect();

    let cancels: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Canceled(cancel) => Some((cancel.client_order_id, cancel.instrument_id)),
            _ => None,
        })
        .collect();

    assert_eq!(
        fills,
        vec![
            (
                ids[0],
                instruments[1].id(),
                Quantity::from("1.000"),
                Price::from("3000.00")
            ),
            (
                ids[1],
                instruments[1].id(),
                Quantity::from("1.000"),
                Price::from("2500.00")
            ),
        ]
    );
    assert_eq!(
        cancels,
        vec![(ids[0], instruments[1].id()), (ids[2], instruments[2].id())]
    );

    if deferred {
        events
            .borrow()
            .iter()
            .filter(|event| !matches!(event, OrderEventAny::Accepted(_)))
            .try_for_each(|event| cache.borrow_mut().update_order(event).map(|_| ()))
            .unwrap();
    }

    let cache = cache.borrow();
    let states: Vec<_> = ids
        .iter()
        .map(|id| {
            let order = cache.order(id).unwrap();
            (order.status(), order.quantity(), order.filled_qty())
        })
        .collect();

    assert_eq!(
        states,
        vec![
            (
                OrderStatus::Canceled,
                Quantity::from("2.000"),
                Quantity::from("1.000")
            ),
            (
                OrderStatus::Filled,
                Quantity::from("1.000"),
                Quantity::from("1.000")
            ),
            (
                OrderStatus::Canceled,
                Quantity::from("1.000"),
                Quantity::from("0.000")
            ),
        ]
    );
}

#[rstest]
fn test_cross_instrument_oto_sibling_fill_cancels_queued_release(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[values(false, true)] deferred: bool,
) {
    let parent = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());

    let child = InstrumentAny::CryptoPerpetual(CryptoPerpetual {
        id: InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        raw_symbol: Symbol::from("BTCUSDT"),
        ..crypto_perpetual_ethusdt
    });

    let config = SimulatedVenueConfig::builder()
        .venue(parent.id().venue)
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1000000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .oto_full_trigger(true)
        .build()
        .unwrap();
    let exchange = get_exchange_with_config(config);
    let cache = exchange.borrow().cache().clone();
    for instrument in [&parent, &child] {
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        exchange
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
    }

    let events = capture_order_events(cache.clone(), deferred);
    let parent_id = ClientOrderId::from("OTO-PARENT");
    let first_id = ClientOrderId::from("OTO-FIRST");
    let second_id = ClientOrderId::from("OTO-SECOND");
    let parent_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(parent.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2.000"))
        .price(Price::from("1500.00"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![first_id, second_id])
        .build();
    let orders = [
        parent_order,
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(child.id())
            .client_order_id(first_id)
            .parent_order_id(parent_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("2.000"))
            .price(Price::from("3000.00"))
            .build(),
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(child.id())
            .client_order_id(second_id)
            .parent_order_id(parent_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("2.000"))
            .price(Price::from("3100.00"))
            .build(),
    ];

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::submitted(
                order,
                AccountId::test_default(),
            ))
            .unwrap();
        exchange
            .borrow_mut()
            .send(TradingCommand::SubmitOrder(SubmitOrder::from_order(
                order,
                TraderId::test_default(),
                None,
                None,
                UUID4::new(),
                0.into(),
            )));
    }

    exchange.borrow_mut().process(0.into());
    for quote in [
        QuoteTick::new(
            child.id(),
            Price::from("4000.00"),
            Price::from("4001.00"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            1.into(),
            1.into(),
        ),
        QuoteTick::new(
            parent.id(),
            Price::from("1499.00"),
            Price::from("1500.00"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            1.into(),
            1.into(),
        ),
    ] {
        exchange.borrow_mut().process_quote_tick(&quote).unwrap();
    }

    if deferred {
        for event in events.borrow().iter() {
            cache.borrow_mut().update_order(event).unwrap();
        }

        events.borrow_mut().clear();
    }

    let pending = OrderPendingUpdateSpec::builder()
        .instrument_id(parent.id())
        .client_order_id(parent_id)
        .account_id(AccountId::test_default())
        .build();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingUpdate(pending))
        .unwrap();
    exchange
        .borrow_mut()
        .send(TradingCommand::ModifyOrder(ModifyOrder::new(
            TraderId::test_default(),
            None,
            StrategyId::test_default(),
            parent.id(),
            parent_id,
            None,
            Some(Quantity::from("1.000")),
            None,
            None,
            UUID4::new(),
            2.into(),
            None,
            None,
            None,
        )));
    exchange.borrow_mut().process(2.into());
    let child_events: Vec<_> = events
        .borrow()
        .iter()
        .filter(|event| event.instrument_id() == child.id())
        .cloned()
        .collect();

    let fills: Vec<_> = child_events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].client_order_id, first_id);
    assert_eq!(fills[0].instrument_id, child.id());
    assert_eq!(fills[0].last_qty, Quantity::from("1.000"));
    assert_eq!(fills[0].last_px, Price::from("4000.00"));
    assert_eq!(fills[0].liquidity_side, LiquiditySide::Taker);
    assert_eq!(child_events.iter().filter(|event| matches!(event, OrderEventAny::Accepted(a) if a.client_order_id == second_id)).count(), 0);

    let cancels: Vec<_> = child_events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Canceled(cancel) => Some(cancel),
            _ => None,
        })
        .collect();

    assert_eq!(cancels.len(), 1);
    assert_eq!(cancels[0].client_order_id, second_id);
    assert_eq!(cancels[0].instrument_id, child.id());
    assert_eq!(
        cancels[0].venue_order_id,
        Some(VenueOrderId::from("BINANCE-2-2"))
    );
    assert_eq!(cancels[0].causation_id, Some(fills[0].event_id));

    for id in [first_id, second_id] {
        assert!(
            !exchange
                .borrow()
                .get_matching_engine(&child.id())
                .unwrap()
                .order_exists(id)
        );
    }
}

fn get_exchange_with_config(config: SimulatedVenueConfig) -> Rc<RefCell<SimulatedExchange>> {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let exchange = Rc::new(RefCell::new(
        SimulatedExchange::new(config, cache.clone(), clock.clone()).unwrap(),
    ));

    let client = BacktestExecutionClient::new(
        TraderId::test_default(),
        AccountId::test_default(),
        &exchange,
        cache,
        clock,
        None,
        None,
    );
    exchange.borrow_mut().register_client(Rc::new(client));
    exchange
}

fn capture_order_events(
    cache: Rc<RefCell<Cache>>,
    deferred: bool,
) -> Rc<RefCell<Vec<OrderEventAny>>> {
    let events = Rc::new(RefCell::new(Vec::new()));
    let captured = events.clone();
    msgbus::register_order_event_endpoint(
        MessagingSwitchboard::exec_engine_process(),
        TypedIntoHandler::from(move |event: OrderEventAny| {
            if !deferred {
                cache.borrow_mut().update_order(&event).unwrap();
            }

            captured.borrow_mut().push(event);
        }),
    );

    events
}

#[rstest]
#[case::fill(false)]
#[case::modify(true)]
fn test_cross_instrument_oto_ouo_update_preserves_child_market(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] modify: bool,
    #[values(false, true)] deferred: bool,
    #[values(0, 3)] precision: u8,
) {
    let OtoExchange {
        exchange,
        events,
        orders: [parent, first, second],
    } = setup_cross_instrument_oto(
        crypto_perpetual_ethusdt,
        Quantity::new(2.0, precision),
        if modify {
            Price::from("5000.00")
        } else {
            Price::from("3000.00")
        },
        deferred,
        true,
        true,
    );

    let first_id = first.client_order_id();

    for quote in [
        QuoteTick::new(
            second.instrument_id(),
            Price::from("1000.00"),
            Price::from("1001.00"),
            Quantity::from("10.000"),
            Quantity::from("10.000"),
            1.into(),
            1.into(),
        ),
        QuoteTick::new(
            parent.instrument_id(),
            Price::from("1499.00"),
            Price::from("1500.00"),
            Quantity::new(2.0, precision),
            Quantity::new(2.0, precision),
            1.into(),
            1.into(),
        ),
        QuoteTick::new(
            second.instrument_id(),
            Price::from("4000.00"),
            Price::from("4001.00"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            2.into(),
            2.into(),
        ),
    ] {
        exchange.borrow_mut().process_quote_tick(&quote).unwrap();
    }

    if modify {
        if deferred {
            let cache = exchange.borrow().cache().clone();
            for event in events.borrow().iter() {
                cache.borrow_mut().update_order(event).unwrap();
            }

            events.borrow_mut().clear();
        }

        exchange
            .borrow_mut()
            .send(TradingCommand::ModifyOrder(ModifyOrder::new(
                TraderId::test_default(),
                None,
                StrategyId::test_default(),
                second.instrument_id(),
                second.client_order_id(),
                None,
                Some(Quantity::from("1.000")),
                None,
                None,
                UUID4::new(),
                2.into(),
                None,
                None,
                None,
            )));
        exchange.borrow_mut().process(2.into());
    }

    let first_fills = events
        .borrow()
        .iter()
        .filter(|event| {
            matches!(event,
        OrderEventAny::Filled(fill) if fill.client_order_id == first_id)
        })
        .count();

    let first_updates: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Updated(update) if update.client_order_id == first_id => Some((
                update.instrument_id,
                update.quantity,
                update.quantity.precision,
            )),
            _ => None,
        })
        .collect();

    assert_eq!(first_fills, 0);
    assert_eq!(
        first_updates,
        vec![(
            parent.instrument_id(),
            Quantity::new(1.0, precision),
            precision
        )]
    );
    exchange
        .borrow_mut()
        .process_quote_tick(&QuoteTick::new(
            parent.instrument_id(),
            Price::from("2500.00"),
            Price::from("2501.00"),
            Quantity::new(10.0, precision),
            Quantity::new(10.0, precision),
            3.into(),
            3.into(),
        ))
        .unwrap();

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id == first_id => Some((
                fill.instrument_id,
                fill.last_px,
                fill.last_qty,
                fill.last_qty.precision,
                fill.position_id,
            )),
            _ => None,
        })
        .collect();

    assert_eq!(
        fills,
        vec![(
            parent.instrument_id(),
            Price::from("2000.00"),
            Quantity::new(1.0, precision),
            precision,
            Some(PositionId::from("BINANCE-1-1"))
        )]
    );
}

#[rstest]
fn test_cross_instrument_oto_ouo_update_preserves_deferred_fills(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[values(false, true)] deferred: bool,
) {
    let OtoExchange {
        exchange,
        events,
        orders: [parent, first, second],
    } = setup_cross_instrument_oto(
        crypto_perpetual_ethusdt,
        Quantity::from("10.000"),
        Price::from("3000.00"),
        deferred,
        true,
        true,
    );

    for quote in [
        QuoteTick::new(
            second.instrument_id(),
            Price::from("1000.00"),
            Price::from("1001.00"),
            Quantity::from("10.000"),
            Quantity::from("10.000"),
            1.into(),
            1.into(),
        ),
        QuoteTick::new(
            parent.instrument_id(),
            Price::from("1499.00"),
            Price::from("1500.00"),
            Quantity::from("10.000"),
            Quantity::from("10.000"),
            1.into(),
            1.into(),
        ),
        QuoteTick::new(
            first.instrument_id(),
            Price::from("2500.00"),
            Price::from("2501.00"),
            Quantity::from("8.000"),
            Quantity::from("8.000"),
            2.into(),
            2.into(),
        ),
        QuoteTick::new(
            second.instrument_id(),
            Price::from("4000.00"),
            Price::from("4001.00"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            3.into(),
            3.into(),
        ),
    ] {
        exchange.borrow_mut().process_quote_tick(&quote).unwrap();
    }

    let first_id = first.client_order_id();

    let updates: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Updated(update) if update.client_order_id == first_id => {
                Some(update.quantity)
            }
            _ => None,
        })
        .collect();

    let cancels: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Canceled(cancel) if cancel.client_order_id == first_id => Some((
                cancel.instrument_id,
                cancel.venue_order_id.map(|id| id.to_string()),
            )),
            _ => None,
        })
        .collect();

    assert_eq!(updates, Vec::<Quantity>::new());
    assert_eq!(
        cancels,
        vec![(first.instrument_id(), Some("BINANCE-1-2".to_string()))]
    );
    assert!(
        !exchange
            .borrow()
            .get_matching_engine(&first.instrument_id())
            .unwrap()
            .order_exists(first_id)
    );
    let cache = exchange.borrow().cache().clone();

    if deferred {
        for event in events.borrow().iter() {
            cache.borrow_mut().update_order(event).unwrap();
        }
    }

    let cache = cache.borrow();
    let first = cache.order(&first_id).unwrap();
    assert_eq!(first.quantity(), Quantity::from("10.000"));
    assert_eq!(first.filled_qty(), Quantity::from("8.000"));
    assert_eq!(first.status(), OrderStatus::Canceled);
}

#[rstest]
#[case::whole(0, "0.400", None)]
#[case::fractional(3, "0.450", Some("0.550"))]
fn test_cross_instrument_oto_resize_preserves_same_instrument_precision(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[case] precision: u8,
    #[case] liquidity: &str,
    #[case] remaining: Option<&str>,
    #[values(false, true)] full_trigger: bool,
    #[values(false, true)] deferred: bool,
) {
    let context = setup_cross_instrument_oto(
        crypto_perpetual_ethusdt,
        Quantity::new(2.0, precision),
        Price::from("3000.00"),
        deferred,
        full_trigger,
        false,
    );
    close_cross_instrument_oto_parent(&context, full_trigger, deferred, Quantity::from(liquidity));
    let [_, first, second] = &context.orders;

    let updates: Vec<_> = context
        .events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Updated(update) if update.client_order_id == first.client_order_id() => {
                Some((
                    update.quantity,
                    update.quantity.precision,
                    update.causation_id,
                ))
            }
            _ => None,
        })
        .collect();

    let cancels = context
        .events
        .borrow()
        .iter()
        .filter(|event| {
            matches!(event,
        OrderEventAny::Canceled(cancel) if cancel.client_order_id == first.client_order_id())
        })
        .count();

    let fills: Vec<_> = context
        .events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id == second.client_order_id() => {
                Some((
                    fill.instrument_id,
                    fill.last_qty,
                    fill.last_px,
                    fill.event_id,
                ))
            }
            _ => None,
        })
        .collect();

    let mut expected_updates = Vec::new();
    if full_trigger {
        expected_updates.push((Quantity::new(1.0, precision), precision));
    }

    if let Some(quantity) = remaining {
        expected_updates.push((Quantity::from(quantity), precision));
    }

    assert_eq!(
        updates
            .iter()
            .map(|(qty, prec, _)| (*qty, *prec))
            .collect::<Vec<_>>(),
        expected_updates,
    );

    if full_trigger && remaining.is_some() {
        assert_eq!(
            updates.last().and_then(|(_, _, cause)| *cause),
            Some(fills[0].3),
        );
    }

    assert_eq!(cancels, usize::from(remaining.is_none()));
    assert_eq!(
        fills
            .iter()
            .map(|(id, qty, px, _)| (*id, *qty, *px))
            .collect::<Vec<_>>(),
        if full_trigger {
            vec![(
                second.instrument_id(),
                Quantity::from(liquidity),
                Price::from("4000.00"),
            )]
        } else {
            Vec::new()
        }
    );
    assert_eq!(
        context
            .exchange
            .borrow()
            .get_matching_engine(&first.instrument_id())
            .unwrap()
            .order_exists(first.client_order_id()),
        remaining.is_some()
    );
}

#[rstest]
fn test_cross_instrument_oto_resize_cancels_child_once(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[values(false, true)] deferred: bool,
) {
    let context = setup_cross_instrument_oto(
        crypto_perpetual_ethusdt,
        Quantity::from("2.000"),
        Price::from("3000.00"),
        deferred,
        true,
        true,
    );
    close_cross_instrument_oto_parent(&context, true, deferred, Quantity::from("1.000"));
    let [_, first, second] = &context.orders;

    let cancels: Vec<_> = context
        .events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Canceled(cancel)
                if cancel.client_order_id == first.client_order_id() =>
            {
                Some((cancel.instrument_id, cancel.venue_order_id))
            }
            _ => None,
        })
        .collect();

    let fills: Vec<_> = context
        .events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id == second.client_order_id() => {
                Some((fill.instrument_id, fill.last_qty, fill.last_px))
            }
            _ => None,
        })
        .collect();

    assert_eq!(
        cancels,
        vec![(
            first.instrument_id(),
            Some(VenueOrderId::from("BINANCE-1-2"))
        )]
    );
    assert_eq!(
        fills,
        vec![(
            second.instrument_id(),
            Quantity::from("1.000"),
            Price::from("4000.00")
        )]
    );
}

struct OtoExchange {
    exchange: Rc<RefCell<SimulatedExchange>>,
    events: Rc<RefCell<Vec<OrderEventAny>>>,
    orders: [OrderAny; 3],
}

fn setup_cross_instrument_oto(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    quantity: Quantity,
    other_price: Price,
    deferred: bool,
    full_trigger: bool,
    ouo: bool,
) -> OtoExchange {
    let precision = quantity.precision;

    let other = InstrumentAny::CryptoPerpetual(CryptoPerpetual {
        id: InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        raw_symbol: Symbol::from("BTCUSDT"),
        ..crypto_perpetual_ethusdt.clone()
    });

    let instrument = InstrumentAny::CryptoPerpetual(CryptoPerpetual {
        size_precision: precision,
        size_increment: if precision == 0 {
            Quantity::from("1")
        } else {
            Quantity::from("0.100")
        },
        ..crypto_perpetual_ethusdt
    });

    let config = SimulatedVenueConfig::builder()
        .venue(instrument.id().venue)
        .oms_type(OmsType::Hedging)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1000000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .oto_full_trigger(full_trigger)
        .build()
        .unwrap();
    let exchange = get_exchange_with_config(config);
    let cache = exchange.borrow().cache().clone();
    for asset in [&instrument, &other] {
        cache.borrow_mut().add_instrument(asset.clone()).unwrap();
        exchange.borrow_mut().add_instrument(asset.clone()).unwrap();
    }

    let events = capture_order_events(cache.clone(), deferred);
    let parent_id = ClientOrderId::from("OTO-OUO-PARENT");
    let first_id = ClientOrderId::from("OTO-OUO-ETH");
    let second_id = ClientOrderId::from("OTO-OUO-BTC");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(quantity)
        .price(Price::from("1500.00"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![first_id, second_id])
        .build();
    let mut first = OrderTestBuilder::new(OrderType::Limit);
    first
        .instrument_id(instrument.id())
        .client_order_id(first_id)
        .parent_order_id(parent_id)
        .side(OrderSide::Sell)
        .quantity(quantity)
        .price(Price::from("2000.00"));

    if ouo {
        first
            .contingency_type(ContingencyType::Ouo)
            .linked_order_ids(vec![second_id]);
    }

    let first = first.build();
    let mut second = OrderTestBuilder::new(OrderType::Limit);
    second
        .instrument_id(other.id())
        .client_order_id(second_id)
        .parent_order_id(parent_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from_raw(quantity.raw(), 3))
        .price(other_price);

    if ouo {
        second
            .contingency_type(ContingencyType::Ouo)
            .linked_order_ids(vec![first_id]);
    }

    let second = second.build();

    for order in [&parent, &first, &second] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::submitted(
                order,
                AccountId::test_default(),
            ))
            .unwrap();
        exchange
            .borrow_mut()
            .send(TradingCommand::SubmitOrder(SubmitOrder::from_order(
                order,
                TraderId::test_default(),
                None,
                None,
                UUID4::new(),
                0.into(),
            )));
    }

    exchange.borrow_mut().process(0.into());

    OtoExchange {
        exchange,
        events,
        orders: [parent, first, second],
    }
}

fn close_cross_instrument_oto_parent(
    context: &OtoExchange,
    full_trigger: bool,
    deferred: bool,
    liquidity: Quantity,
) {
    let [parent, _, second] = &context.orders;
    for quote in [
        QuoteTick::new(
            second.instrument_id(),
            Price::from("4000.00"),
            Price::from("4001.00"),
            liquidity,
            liquidity,
            1.into(),
            1.into(),
        ),
        QuoteTick::new(
            parent.instrument_id(),
            Price::from("1499.00"),
            Price::from("1500.00"),
            Quantity::new(1.0, parent.quantity().precision),
            Quantity::new(1.0, parent.quantity().precision),
            1.into(),
            1.into(),
        ),
    ] {
        context
            .exchange
            .borrow_mut()
            .process_quote_tick(&quote)
            .unwrap();
    }

    if deferred {
        let cache = context.exchange.borrow().cache().clone();
        for event in context.events.borrow().iter() {
            cache.borrow_mut().update_order(event).unwrap();
        }
    }

    context.events.borrow_mut().clear();

    let command = if full_trigger {
        TradingCommand::ModifyOrder(ModifyOrder::new(
            parent.trader_id(),
            None,
            parent.strategy_id(),
            parent.instrument_id(),
            parent.client_order_id(),
            None,
            Some(Quantity::new(1.0, parent.quantity().precision)),
            None,
            None,
            UUID4::new(),
            2.into(),
            None,
            None,
            None,
        ))
    } else {
        TradingCommand::CancelOrder(CancelOrder::new(
            parent.trader_id(),
            None,
            parent.strategy_id(),
            parent.instrument_id(),
            parent.client_order_id(),
            None,
            UUID4::new(),
            2.into(),
            None,
            None,
            None,
        ))
    };

    context.exchange.borrow_mut().send(command);
    context.exchange.borrow_mut().process(2.into());
}

#[rstest]
fn test_same_instrument_oto_resize_preserves_valid_quantity_precision(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[values(false, true)] full_trigger: bool,
    #[values(false, true)] deferred: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(CryptoPerpetual {
        size_increment: Quantity::from("0.100"),
        ..crypto_perpetual_ethusdt
    });

    let config = SimulatedVenueConfig::builder()
        .venue(instrument.id().venue)
        .oms_type(OmsType::Hedging)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1000000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .oto_full_trigger(full_trigger)
        .build()
        .unwrap();
    let exchange = get_exchange_with_config(config);
    let cache = exchange.borrow().cache().clone();
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    exchange
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    let events = capture_order_events(cache.clone(), deferred);
    let parent_id = ClientOrderId::from("OTO-PRECISION-PARENT");
    let child_id = ClientOrderId::from("OTO-PRECISION-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2.000"))
        .price(Price::from("1500.00"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .build();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .parent_order_id(parent_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("2.000"))
        .price(Price::from("2000.00"))
        .build();

    for order in [&parent, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::submitted(
                order,
                AccountId::test_default(),
            ))
            .unwrap();
        exchange
            .borrow_mut()
            .send(TradingCommand::SubmitOrder(SubmitOrder::from_order(
                order,
                TraderId::test_default(),
                None,
                None,
                UUID4::new(),
                0.into(),
            )));
    }

    exchange.borrow_mut().process(0.into());
    exchange
        .borrow_mut()
        .process_quote_tick(&QuoteTick::new(
            instrument.id(),
            Price::from("1499.00"),
            Price::from("1500.00"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            1.into(),
            1.into(),
        ))
        .unwrap();
    exchange
        .borrow_mut()
        .process_quote_tick(&QuoteTick::new(
            instrument.id(),
            Price::from("1599.00"),
            Price::from("1600.00"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            2.into(),
            2.into(),
        ))
        .unwrap();

    if deferred {
        for event in events.borrow().iter() {
            cache.borrow_mut().update_order(event).unwrap();
        }
    }

    events.borrow_mut().clear();
    exchange
        .borrow_mut()
        .send(TradingCommand::ModifyOrder(ModifyOrder::new(
            parent.trader_id(),
            None,
            parent.strategy_id(),
            instrument.id(),
            parent_id,
            None,
            Some(Quantity::from("1.550")),
            None,
            None,
            UUID4::new(),
            2.into(),
            None,
            None,
            None,
        )));
    exchange.borrow_mut().process(2.into());

    let updates: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Updated(update) => Some((
                update.client_order_id,
                update.quantity,
                update.quantity.precision,
            )),
            _ => None,
        })
        .collect();

    assert_eq!(
        updates,
        vec![
            (parent_id, Quantity::from("1.550"), 3),
            (child_id, Quantity::from("1.550"), 3)
        ]
    );
    assert_eq!(
        exchange
            .borrow()
            .get_matching_engine(&instrument.id())
            .unwrap()
            .order_exists(child_id),
        !full_trigger
    );
}
