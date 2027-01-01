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

use std::{cell::RefCell, rc::Rc};

use nautilus_backtest::{
    config::SimulatedVenueConfig, exchange::SimulatedExchange,
    execution_client::BacktestExecutionClient,
};
use nautilus_common::{
    cache::Cache,
    clock::VirtualClock,
    messages::execution::{SubmitOrder, TradingCommand},
    msgbus::{self, MessagingSwitchboard, stubs::get_typed_into_message_saving_handler},
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_execution::models::fee::{FeeModelAny, MakerTakerFeeModel};
#[cfg(feature = "defi")]
use nautilus_model::enums::CurrencyType;
use nautilus_model::{
    accounts::{Account, AccountAny, MarginAccount},
    data::{Bar, BarType, MarkPriceUpdate, TradeTick},
    enums::{AccountType, AggressorSide, BookType, ContingencyType, OmsType, OrderSide, OrderType},
    events::{AccountState, OrderEventAny},
    identifiers::{AccountId, ClientOrderId, InstrumentId, Symbol, TradeId, TraderId, Venue},
    instruments::{CurrencyPair, Instrument, InstrumentAny, stubs::audusd_sim},
    orders::{OrderTestBuilder, stubs::TestOrderEventStubs},
    stubs::TestDefault,
    types::{
        AccountBalance, Currency, MarginBalance, Money, Price, Quantity, money::MoneyRaw,
        price::PRICE_UNDEF,
    },
};
use rstest::rstest;
use rust_decimal::Decimal;

use super::{
    add_fx_position, add_fx_position_with_side, add_fx_quote, register_order_event_saving_handler,
};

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
