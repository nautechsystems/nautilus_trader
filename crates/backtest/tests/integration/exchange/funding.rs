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

use std::{cell::RefCell, rc::Rc, str::FromStr};

use nautilus_backtest::exchange::SimulatedExchange;
use nautilus_common::{
    cache::Cache,
    clock::VirtualClock,
    msgbus::{
        self, ShareableMessageHandler,
        stubs::{get_any_saving_handler, get_typed_message_saving_handler},
        typed_handler::TypedHandler,
    },
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_execution::engine::ExecutionEngine;
use nautilus_model::{
    accounts::{AccountAny, MarginAccount},
    data::{BookOrder, FundingRateUpdate, MarkPriceUpdate, OrderBookDelta, QuoteTick},
    enums::{
        AccountType, BookAction, BookType, OmsType, OrderSide, OrderType, PositionAdjustmentType,
    },
    events::{AccountState, FundingSettlement, PositionEvent},
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, PositionId, Symbol, TradeId, Venue, VenueOrderId,
    },
    instruments::{
        CryptoPerpetual, CurrencyPair, Instrument, InstrumentAny,
        stubs::{audusd_sim, btcusd_bybit, crypto_perpetual_ethusdt, default_fx_ccy},
    },
    orders::{OrderTestBuilder, stubs::TestOrderEventStubs},
    position::Position,
    types::{AccountBalance, Currency, MarginBalance, Money, Price, Quantity},
};
use nautilus_testkit::cache::TestCacheDatabaseControl;
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

use super::{
    build_exchange_with_options, get_exchange, pre_populate_cash_account,
    pre_populate_margin_account_with_balance,
};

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
