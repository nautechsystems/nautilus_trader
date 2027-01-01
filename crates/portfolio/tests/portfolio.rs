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

#![warn(clippy::clone_on_ref_ptr)]

use std::{cell::RefCell, rc::Rc, sync::Arc};

use nautilus_analysis::{Returns, analyzer::Statistic, statistic::PortfolioStatistic};
use nautilus_common::{
    cache::{Cache, CacheSnapshotRef},
    clock::{Clock, VirtualClock},
    msgbus::{self, MessageBus, MessagingSwitchboard, TypedHandler, switchboard},
    timer::TimeEventCallback,
};
use nautilus_core::{
    DurationNanos, Params, UUID4, UnixNanos, approx_eq, datetime::NANOSECONDS_IN_DAY,
};
use nautilus_model::{
    accounts::{Account, AccountAny},
    data::{Bar, BarType, MarkPriceUpdate, QuoteTick},
    enums::{
        AccountType, CurrencyType, LiquiditySide, OmsType, OptionPremiumStyle, OrderSide,
        OrderType, PositionAdjustmentType, PositionSide, TrailingOffsetType,
    },
    events::{
        AccountState, OrderAccepted, OrderEventAny, OrderFillVoided, OrderFilled,
        OrderPendingCancel, OrderPendingUpdate, OrderSubmitted, PortfolioSnapshot,
        PositionAdjusted, PositionChanged, PositionClosed, PositionEvent, PositionOpened,
        account::{
            state::{
                BALANCES_ACCRUED_INFO_KEY, BALANCES_ARE_CASH_INFO_KEY, BALANCES_ARE_EQUITY_INFO_KEY,
            },
            stubs::{betting_account_state, cash_account_state},
        },
        order::{
            spec::{
                OrderCancelRejectedSpec, OrderFillVoidedSpec, OrderFilledSpec,
                OrderModifyRejectedSpec, OrderRejectedSpec, OrderTriggeredSpec,
            },
            stubs::{
                order_accepted, order_filled, order_rejected_insufficient_margin, order_submitted,
            },
        },
    },
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, Symbol, TradeId, TraderId,
        Venue, VenueOrderId,
        stubs::{account_id, uuid4},
    },
    instruments::{
        BinaryOption, CryptoFuture, CryptoPerpetual, CurrencyPair, Instrument, InstrumentAny,
        stubs::{
            audusd_sim, betting, binary_option, btcusd_bybit, cfd_gold, commodity_gold,
            crypto_futures_spread_btc_deribit, crypto_option_btc_deribit, currency_pair_btcusdt,
            currency_pair_ethusdt, default_fx_ccy, equity_aapl, ethusd_bybit, futures_contract_es,
            futures_spread_es, option_contract_appl, option_spread,
        },
    },
    orders::{
        Order, OrderAny, OrderTestBuilder,
        stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
    },
    position::Position,
    stubs::TestDefault,
    types::{
        AccountBalance, Currency, MarginBalance, Money, PRICE_UNDEF, Price, Quantity,
        money::{MONEY_MAX, MONEY_RAW_MAX, MoneyRaw},
    },
};
use nautilus_portfolio::{Portfolio, config::PortfolioConfig};
use rstest::{fixture, rstest};
use rust_decimal::{Decimal, prelude::FromPrimitive};
use rust_decimal_macros::dec;

// Venue is already imported above

#[rstest]
#[case::cash(AccountType::Cash)]
#[case::margin(AccountType::Margin)]
fn test_account_endpoint_applies_and_publishes_once(#[case] account_type: AccountType) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let _portfolio = Portfolio::new(clock, Rc::clone(&cache), None);
    let received = Rc::new(RefCell::new(Vec::new()));
    let handler = TypedHandler::from({
        let received = Rc::clone(&received);
        let cache = Rc::clone(&cache);
        move |event: &AccountState| {
            let cache = cache.borrow();
            let account = cache.account(&event.account_id).unwrap();
            assert_eq!(account.last_event().unwrap(), *event);
            assert_eq!(
                account.balances().into_values().collect::<Vec<_>>(),
                event.balances
            );
            received
                .borrow_mut()
                .push((event.event_id, account.events().len()));
        }
    });
    msgbus::subscribe_account_state("events.account.*".into(), handler.clone(), Some(20));
    let mut expected = Vec::new();

    for (index, amount) in ["100.00 USD", "0.00 USD"].into_iter().enumerate() {
        let event = AccountState::new(
            AccountId::from("SIM-001"),
            account_type,
            vec![AccountBalance::new(
                Money::from(amount),
                Money::zero(Currency::USD()),
                Money::from(amount),
            )],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::from(index as u64 + 1),
            UnixNanos::from(index as u64 + 1),
            Some(Currency::USD()),
        );
        msgbus::send_account_state(MessagingSwitchboard::portfolio_update_account(), &event);
        expected.push((event.event_id, index + 1));
    }
    assert_eq!(*received.borrow(), expected);
    msgbus::unsubscribe_account_state("events.account.*".into(), &handler);
}

#[rstest]
#[case::cash_update(AccountType::Cash, true)]
#[case::wallet_initial(AccountType::Wallet, false)]
#[case::wallet_update(AccountType::Wallet, true)]
fn test_rejected_account_update_is_not_published(
    #[case] account_type: AccountType,
    #[case] existing_account: bool,
    #[values(false, true)] endpoint: bool,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::new(RefCell::new(Cache::default())),
        None,
    );
    let account_id = AccountId::from("SIM-001");
    let state = |amount: &str| {
        AccountState::new(
            account_id,
            account_type,
            vec![AccountBalance::new(
                Money::from(amount),
                Money::zero(Currency::USD()),
                Money::from(amount),
            )],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
            (account_type != AccountType::Wallet).then_some(Currency::USD()),
        )
    };
    let initial = state("100.00 USD");

    if existing_account {
        portfolio.update_account(&initial);
    }
    let received = Rc::new(RefCell::new(Vec::new()));
    let handler = TypedHandler::from({
        let received = Rc::clone(&received);
        move |event: &AccountState| received.borrow_mut().push(event.clone())
    });
    msgbus::subscribe_account_state("events.account.*".into(), handler.clone(), None);
    let rejected = state("-1.00 USD");

    if endpoint {
        msgbus::send_account_state(MessagingSwitchboard::portfolio_update_account(), &rejected);
    } else {
        portfolio.update_account(&rejected);
    }
    assert!(received.borrow().is_empty());
    let cache = portfolio.cache().borrow();

    if existing_account {
        let account = cache.account(&account_id).unwrap();
        assert_eq!(account.last_event(), Some(initial));
        assert_eq!(account.events().len(), 1);
    } else {
        assert!(cache.account(&account_id).is_none());
    }
    msgbus::unsubscribe_account_state("events.account.*".into(), &handler);
}

#[fixture]
fn simple_cache() -> Cache {
    Cache::new(None, None)
}

#[fixture]
fn clock() -> VirtualClock {
    VirtualClock::new()
}

#[fixture]
fn venue() -> Venue {
    Venue::test_default()
}

#[fixture]
fn instrument_audusd(audusd_sim: CurrencyPair) -> InstrumentAny {
    InstrumentAny::CurrencyPair(audusd_sim)
}

#[fixture]
fn instrument_gbpusd() -> InstrumentAny {
    InstrumentAny::CurrencyPair(default_fx_ccy(
        Symbol::from("GBP/USD"),
        Some(Venue::test_default()),
    ))
}

#[expect(clippy::too_many_arguments)]
fn build_order_filled(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    account_id: AccountId,
    trade_id: TradeId,
    order_side: OrderSide,
    order_type: OrderType,
    last_qty: Quantity,
    last_px: Price,
    currency: Currency,
    liquidity_side: LiquiditySide,
    position_id: Option<PositionId>,
    commission: Option<Money>,
) -> OrderFilled {
    OrderFilledSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .venue_order_id(venue_order_id)
        .account_id(account_id)
        .trade_id(trade_id)
        .order_side(order_side)
        .order_type(order_type)
        .last_qty(last_qty)
        .last_px(last_px)
        .currency(currency)
        .liquidity_side(liquidity_side)
        .maybe_position_id(position_id)
        .maybe_commission(commission)
        .build()
}

#[fixture]
fn instrument_btcusdt(currency_pair_btcusdt: CurrencyPair) -> InstrumentAny {
    InstrumentAny::CurrencyPair(currency_pair_btcusdt)
}

#[fixture]
fn instrument_ethusdt(ethusd_bybit: CryptoPerpetual) -> InstrumentAny {
    InstrumentAny::CryptoPerpetual(ethusd_bybit)
}

#[fixture]
fn instrument_usd_usdt_future() -> InstrumentAny {
    usd_usdt_future(Currency::USD())
}

fn usd_usdt_future(quote_currency: Currency) -> InstrumentAny {
    InstrumentAny::CryptoFuture(
        CryptoFuture::builder()
            .instrument_id(InstrumentId::from("ETHUSD-123.SIM"))
            .raw_symbol(Symbol::from("ETHUSD-123"))
            .underlying(Currency::ETH())
            .quote_currency(quote_currency)
            .settlement_currency(Currency::USDT())
            .is_inverse(false)
            .activation_ns(0.into())
            .expiration_ns(0.into())
            .price_precision(2)
            .size_precision(0)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("1"))
            .ts_event(0.into())
            .ts_init(0.into())
            .build()
            .unwrap(),
    )
}

#[fixture]
fn portfolio(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
    instrument_gbpusd: InstrumentAny,
    instrument_btcusdt: InstrumentAny,
    instrument_ethusdt: InstrumentAny,
) -> Portfolio {
    simple_cache.add_instrument(instrument_audusd).unwrap();
    simple_cache.add_instrument(instrument_gbpusd).unwrap();
    simple_cache.add_instrument(instrument_btcusdt).unwrap();
    simple_cache.add_instrument(instrument_ethusdt).unwrap();

    Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    )
}

use indexmap::IndexMap;

fn get_cash_account(accountid: Option<&str>) -> AccountState {
    AccountState::new(
        match accountid {
            Some(account_id_str) => AccountId::new(account_id_str),
            None => account_id(),
        },
        AccountType::Cash,
        vec![
            AccountBalance::new(
                Money::new(10.000_000_00, Currency::BTC()),
                Money::zero(Currency::BTC()),
                Money::new(10.000_000_00, Currency::BTC()),
            ),
            AccountBalance::new(
                Money::new(10.000, Currency::USD()),
                Money::zero(Currency::USD()),
                Money::new(10.000, Currency::USD()),
            ),
            AccountBalance::new(
                Money::new(100_000.000, Currency::USDT()),
                Money::zero(Currency::USDT()),
                Money::new(100_000.000, Currency::USDT()),
            ),
            AccountBalance::new(
                Money::new(20.000, Currency::ETH()),
                Money::zero(Currency::ETH()),
                Money::new(20.000, Currency::ETH()),
            ),
        ],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        None,
    )
}

fn get_margin_account(accountid: Option<&str>) -> AccountState {
    AccountState::new(
        match accountid {
            Some(account_id_str) => AccountId::new(account_id_str),
            None => account_id(),
        },
        AccountType::Margin,
        vec![
            AccountBalance::new(
                Money::new(10.000, Currency::BTC()),
                Money::zero(Currency::BTC()),
                Money::new(10.000, Currency::BTC()),
            ),
            AccountBalance::new(
                Money::new(20.000, Currency::ETH()),
                Money::zero(Currency::ETH()),
                Money::new(20.000, Currency::ETH()),
            ),
            AccountBalance::new(
                Money::new(100_000.000, Currency::USDT()),
                Money::zero(Currency::USDT()),
                Money::new(100_000.000, Currency::USDT()),
            ),
            AccountBalance::new(
                Money::new(10.000, Currency::USD()),
                Money::zero(Currency::USD()),
                Money::new(10.000, Currency::USD()),
            ),
            AccountBalance::new(
                Money::new(10.000, Currency::GBP()),
                Money::zero(Currency::GBP()),
                Money::new(10.000, Currency::GBP()),
            ),
        ],
        Vec::new(),
        true,
        uuid4(),
        0.into(),
        0.into(),
        None,
    )
}

fn usd_balance_total(portfolio: &Portfolio, account_id: AccountId) -> Money {
    portfolio
        .cache()
        .borrow()
        .account_owned(&account_id)
        .unwrap()
        .balance_total(Some(Currency::USD()))
        .unwrap()
}

fn get_quote_tick(
    instrument: &InstrumentAny,
    bid: f64,
    ask: f64,
    bid_size: f64,
    ask_size: f64,
) -> QuoteTick {
    QuoteTick::new(
        instrument.id(),
        Price::new(bid, 0),
        Price::new(ask, 0),
        Quantity::new(bid_size, 0),
        Quantity::new(ask_size, 0),
        0.into(),
        0.into(),
    )
}

fn get_bar(
    instrument: &InstrumentAny,
    open: f64,
    high: f64,
    low: f64,
    close: f64,
    volume: f64,
) -> Bar {
    let bar_type_str = format!("{}-1-MINUTE-LAST-EXTERNAL", instrument.id());
    Bar::new(
        BarType::from(bar_type_str),
        Price::new(open, 0),
        Price::new(high, 0),
        Price::new(low, 0),
        Price::new(close, 0),
        Quantity::new(volume, 0),
        0.into(),
        0.into(),
    )
}

fn submit_order(order: &OrderAny) -> OrderSubmitted {
    order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        account_id(),
        uuid4(),
    )
}

fn accept_order(order: &OrderAny) -> OrderAccepted {
    order_accepted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        account_id(),
        order.venue_order_id().unwrap_or(VenueOrderId::new("1")),
        uuid4(),
    )
}

fn fill_order(order: &OrderAny) -> OrderFilled {
    order_filled(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        uuid4(),
    )
}

fn get_open_position(position: &Position) -> PositionOpened {
    PositionOpened {
        trader_id: position.trader_id,
        strategy_id: position.strategy_id,
        instrument_id: position.instrument_id,
        position_id: position.id,
        account_id: position.account_id,
        opening_order_id: position.opening_order_id,
        entry: position.entry,
        side: position.side,
        signed_qty: position.signed_qty,
        quantity: position.quantity,
        last_qty: position.quantity,
        last_px: Price::from_decimal_dp(position.avg_px_open, 0).unwrap(),
        currency: position.settlement_currency,
        avg_px_open: position.avg_px_open,
        realized_pnl: position.realized_pnl,
        event_id: UUID4::new(),
        ts_event: 0.into(),
        ts_init: 0.into(),
    }
}

fn get_closed_position(position: &Position) -> PositionClosed {
    PositionClosed {
        trader_id: position.trader_id,
        strategy_id: position.strategy_id,
        instrument_id: position.instrument_id,
        position_id: position.id,
        account_id: position.account_id,
        opening_order_id: position.opening_order_id,
        closing_order_id: None,
        entry: position.entry,
        side: PositionSide::Flat,
        signed_qty: 0.into(),
        quantity: Quantity::from("0"),
        peak_quantity: position.quantity,
        last_qty: position.quantity,
        last_px: Price::from_decimal_dp(position.avg_px_open, 0).unwrap(),
        currency: position.settlement_currency,
        avg_px_open: position.avg_px_open,
        avg_px_close: Some(position.avg_px_open),
        realized_return: 0.0,
        realized_pnl: Some(Money::zero(position.settlement_currency)),
        unrealized_pnl: Money::zero(position.settlement_currency),
        duration: DurationNanos::default(),
        event_id: UUID4::new(),
        ts_opened: 0.into(),
        ts_closed: Some(0.into()),
        ts_event: 0.into(),
        ts_init: 0.into(),
    }
}

fn get_changed_position(position: &Position) -> PositionChanged {
    PositionChanged {
        trader_id: position.trader_id,
        strategy_id: position.strategy_id,
        instrument_id: position.instrument_id,
        position_id: position.id,
        account_id: position.account_id,
        opening_order_id: position.opening_order_id,
        entry: position.entry,
        side: position.side,
        signed_qty: position.signed_qty,
        quantity: position.quantity,
        last_qty: position.quantity,
        last_px: Price::from_decimal_dp(position.avg_px_open, 0).unwrap(),
        currency: position.settlement_currency,
        avg_px_open: position.avg_px_open,
        ts_event: 0.into(),
        ts_init: 0.into(),
        peak_quantity: position.quantity,
        avg_px_close: Some(position.avg_px_open),
        realized_return: position.avg_px_open.as_f64(),
        realized_pnl: Some(Money::new(10.0, Currency::USD())),
        unrealized_pnl: Money::new(10.0, Currency::USD()),
        event_id: UUID4::new(),
        ts_opened: 0.into(),
    }
}

fn get_close_position(position: &Position) -> PositionClosed {
    PositionClosed {
        trader_id: position.trader_id,
        strategy_id: position.strategy_id,
        instrument_id: position.instrument_id,
        position_id: position.id,
        account_id: position.account_id,
        opening_order_id: position.opening_order_id,
        entry: position.entry,
        side: position.side,
        signed_qty: position.signed_qty,
        quantity: position.quantity,
        last_qty: position.quantity,
        last_px: Price::from_decimal_dp(position.avg_px_open, 0).unwrap(),
        currency: position.settlement_currency,
        avg_px_open: position.avg_px_open,
        ts_event: 0.into(),
        ts_init: 0.into(),
        peak_quantity: position.quantity,
        avg_px_close: Some(position.avg_px_open),
        realized_return: position.avg_px_open.as_f64(),
        realized_pnl: Some(Money::new(10.0, Currency::USD())),
        unrealized_pnl: Money::new(10.0, Currency::USD()),
        closing_order_id: Some(ClientOrderId::new("SSD")),
        duration: DurationNanos::default(),
        event_id: UUID4::new(),
        ts_opened: 0.into(),
        ts_closed: None,
    }
}

#[rstest]
fn test_account_when_account_returns_the_account_facade(mut portfolio: Portfolio) {
    let account_id = "BINANCE-1513111";
    let state = get_cash_account(Some(account_id));

    portfolio.update_account(&state);

    let cache = portfolio.cache().borrow_mut();
    let account = cache.account(&AccountId::new(account_id)).unwrap();
    assert_eq!(account.id().get_issuer(), "BINANCE".into());
    assert_eq!(account.id().get_issuers_id(), "1513111");
}

#[rstest]
fn test_balances_locked_when_no_account_for_venue_returns_none(portfolio: Portfolio, venue: Venue) {
    let result = portfolio.balances_locked(&venue, None);
    assert_eq!(result, IndexMap::new());
}

#[rstest]
fn test_instrument_initial_margins_when_no_account_for_venue_returns_none(
    portfolio: Portfolio,
    venue: Venue,
) {
    let result = portfolio.instrument_initial_margins(&venue, None);
    assert_eq!(result, IndexMap::new());
}

#[rstest]
fn test_instrument_maintenance_margins_when_no_account_for_venue_returns_none(
    portfolio: Portfolio,
    venue: Venue,
) {
    let result = portfolio.instrument_maintenance_margins(&venue, None);
    assert_eq!(result, IndexMap::new());
}

fn margin_account_state_with_reservations(
    account_id: AccountId,
    instrument_id: InstrumentId,
    locked: &str,
    initial: &str,
    maintenance: &str,
) -> AccountState {
    let total = Money::from("1000 USD");
    let locked = Money::from(locked);
    let balance = AccountBalance::new(total, locked, total - locked);
    let initial = Money::from(initial);
    let maintenance = Money::from(maintenance);
    let margin = MarginBalance::new(initial, maintenance, Some(instrument_id));
    let event_id = uuid4();

    AccountState::new(
        account_id,
        AccountType::Margin,
        vec![balance],
        vec![margin],
        true,
        event_id,
        0.into(),
        0.into(),
        None,
    )
}

type AccountQueryResult = (
    IndexMap<Currency, Money>,
    IndexMap<InstrumentId, Money>,
    IndexMap<InstrumentId, Money>,
);

fn query_account(
    portfolio: &Portfolio,
    venue: &Venue,
    account_id: Option<&AccountId>,
) -> AccountQueryResult {
    (
        portfolio.balances_locked(venue, account_id),
        portfolio.instrument_initial_margins(venue, account_id),
        portfolio.instrument_maintenance_margins(venue, account_id),
    )
}

fn expected_account_query(
    instrument_id: InstrumentId,
    locked: &str,
    initial: &str,
    maintenance: &str,
) -> AccountQueryResult {
    let locked = Money::from(locked);
    let initial = Money::from(initial);
    let maintenance = Money::from(maintenance);

    (
        IndexMap::from([(Currency::USD(), locked)]),
        IndexMap::from([(instrument_id, initial)]),
        IndexMap::from([(instrument_id, maintenance)]),
    )
}

#[rstest]
#[case::first_added_first(false)]
#[case::second_added_first(true)]
fn test_account_queries_select_same_issuer_accounts_by_account_id(
    mut portfolio: Portfolio,
    #[case] reversed: bool,
) {
    let venue = Venue::from("BINANCE");
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
    let account_a = AccountId::from("BINANCE-001");
    let account_b = AccountId::from("BINANCE-002");
    let state_a = margin_account_state_with_reservations(
        account_a,
        instrument_id,
        "100 USD",
        "30 USD",
        "15 USD",
    );
    let state_b = margin_account_state_with_reservations(
        account_b,
        instrument_id,
        "250 USD",
        "70 USD",
        "35 USD",
    );
    let mut states = vec![state_a, state_b];

    if reversed {
        states.reverse();
    }

    for state in &states {
        portfolio.update_account(state);
    }

    let result_a = query_account(&portfolio, &venue, Some(&account_a));
    let result_b = query_account(&portfolio, &venue, Some(&account_b));
    let result_venue_only = query_account(&portfolio, &venue, None);

    assert_eq!(
        result_a,
        expected_account_query(instrument_id, "100 USD", "30 USD", "15 USD")
    );
    assert_eq!(
        result_b,
        expected_account_query(instrument_id, "250 USD", "70 USD", "35 USD")
    );
    assert_eq!(
        result_venue_only,
        (IndexMap::new(), IndexMap::new(), IndexMap::new())
    );
}

#[rstest]
fn test_account_queries_resolve_broker_account_by_id_not_instrument_venue(
    mut portfolio: Portfolio,
) {
    let broker_venue = Venue::from("IB");
    let exchange_venue = Venue::from("XCME");
    let instrument_id = InstrumentId::from("ESZ6.XCME");
    let account_id = AccountId::from("IB-DU123456");
    let unknown_account_id = AccountId::from("IB-UNKNOWN");
    let state = margin_account_state_with_reservations(
        account_id,
        instrument_id,
        "100 USD",
        "30 USD",
        "15 USD",
    );
    portfolio.update_account(&state);

    let result_by_id = query_account(&portfolio, &exchange_venue, Some(&account_id));
    let result_broker_venue = query_account(&portfolio, &broker_venue, None);
    let result_exchange_venue = query_account(&portfolio, &exchange_venue, None);
    let result_unknown_id = query_account(&portfolio, &broker_venue, Some(&unknown_account_id));

    let expected = expected_account_query(instrument_id, "100 USD", "30 USD", "15 USD");
    let empty = (IndexMap::new(), IndexMap::new(), IndexMap::new());
    assert_eq!(result_by_id, expected);
    assert_eq!(result_broker_venue, expected);
    assert_eq!(result_exchange_venue, empty);
    assert_eq!(result_unknown_id, empty);
}

#[rstest]
fn test_unrealized_pnl_for_instrument_when_no_instrument_returns_none(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    portfolio.update_account(&get_margin_account(Some("SIM-001")));
    portfolio
        .cache()
        .borrow_mut()
        .purge_instrument(instrument_audusd.id());

    let result = portfolio.unrealized_pnl(&instrument_audusd.id());
    assert!(result.is_none());
}

#[rstest]
fn test_unrealized_pnl_for_venue_when_no_account_returns_empty_dict(
    mut portfolio: Portfolio,
    venue: Venue,
) {
    let result = portfolio.unrealized_pnls(&venue, None, None);
    assert_eq!(result, Some(IndexMap::new()));
}

#[rstest]
fn test_realized_pnl_for_instrument_when_no_instrument_returns_none(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    portfolio.update_account(&get_margin_account(Some("SIM-001")));
    portfolio
        .cache()
        .borrow_mut()
        .purge_instrument(instrument_audusd.id());

    let result = portfolio.realized_pnl(&instrument_audusd.id());
    assert!(result.is_none());
}

#[rstest]
fn test_realized_pnl_for_venue_when_no_account_returns_empty_dict(
    mut portfolio: Portfolio,
    venue: Venue,
) {
    let result = portfolio.realized_pnls(&venue, None, None);
    assert_eq!(result, Some(IndexMap::new()));
}

#[rstest]
fn test_pnl_resolves_account_via_position_when_venue_mismatches(
    mut simple_cache: Cache,
    clock: VirtualClock,
) {
    // Broker-routed instrument: account registered under broker venue `IB`
    // while the instrument carries the exchange MIC `IBIS`.
    let account_id = AccountId::new("IB-DUN433229");
    let instrument = InstrumentAny::CurrencyPair(default_fx_ccy(
        Symbol::from("EUR/USD"),
        Some(Venue::new("IBIS")),
    ));
    let instrument_id = instrument.id();
    simple_cache.add_instrument(instrument.clone()).unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));

    let fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("100"),
        Price::from("1.00000"),
        PositionId::new("P-BROKER-ROUTED"),
    );
    let position = Position::new(&instrument, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let quote = get_quote_tick(&instrument, 1.0010, 1.0011, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    portfolio.initialize_positions();
    assert!(
        portfolio.is_initialized(),
        "position init should resolve via the position-owning account"
    );

    assert!(
        portfolio.unrealized_pnl(&instrument_id).is_some(),
        "unrealized PnL should resolve via the position-owning account"
    );
    assert!(
        portfolio.realized_pnl(&instrument_id).is_some(),
        "realized PnL should resolve via the position-owning account"
    );

    let equity = portfolio.equity(&Venue::new("IBIS"), None);
    assert!(
        !equity.is_empty(),
        "equity should resolve via the position-owning account"
    );
}

#[rstest]
fn test_initialization_preserves_reported_margin_balances(
    #[values(false, true)] calculated: bool,
    #[values(false, true)] delayed_quote: bool,
    #[values(false, true)] open_order: bool,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();
    let currency = Currency::USDG();
    let account_id = AccountId::new("LIGHTER_ROBINHOOD-001");
    let money = |value| Money::from_decimal(value, currency).unwrap();
    let mut perp = btcusd_bybit();
    perp.id = InstrumentId::from("BTC-PERP.LIGHTER_ROBINHOOD");
    perp.quote_currency = currency;
    perp.settlement_currency = currency;
    perp.is_inverse = false;
    perp.margin_init = dec!(0.05);
    perp.margin_maint = dec!(0.03);
    let instrument = InstrumentAny::CryptoPerpetual(perp);
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        None,
    );

    let reserved = if calculated { dec!(0) } else { dec!(750) };
    let balances = vec![
        AccountBalance::new(
            money(dec!(1000)),
            money(reserved),
            money(dec!(1000) - reserved),
        ),
        AccountBalance::new(
            Money::from("1234 EUR"),
            Money::from("89 EUR"),
            Money::from("1145 EUR"),
        ),
    ];

    let margins = if calculated {
        vec![]
    } else {
        vec![
            MarginBalance::new(money(dec!(750)), money(dec!(0)), None),
            MarginBalance::new(money(dec!(17)), money(dec!(19)), Some(instrument.id())),
        ]
    };

    let state = AccountState::new(
        account_id,
        AccountType::Margin,
        balances.clone(),
        margins.clone(),
        true,
        UUID4::new(),
        0.into(),
        0.into(),
        None,
    );

    portfolio.update_account(&state);
    cache
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(calculated);
    let fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("10000.0"),
        PositionId::new("P-5578"),
    );
    let position = Position::new(&instrument, fill);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    if open_order {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(ClientOrderId::new("O-5578"))
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1"))
            .price(Price::from("1000.0"))
            .build();
        let accepted =
            TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::new("V-5578"));
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        cache.borrow_mut().update_order(&accepted).unwrap();
    }

    let quote = QuoteTick::new(
        instrument.id(),
        Price::from("10000.0"),
        Price::from("10001.0"),
        Quantity::from("2"),
        Quantity::from("3"),
        1.into(),
        1.into(),
    );

    if !delayed_quote {
        cache.borrow_mut().add_quote(quote).unwrap();
    }

    portfolio.initialize_orders();
    portfolio.initialize_positions();

    if delayed_quote {
        assert!(!portfolio.is_initialized());
        cache.borrow_mut().add_quote(quote).unwrap();
        portfolio.update_quote_tick(&quote);
        assert!(portfolio.is_initialized());
    }

    for _ in 0..2 {
        portfolio.initialize_orders();
        portfolio.initialize_positions();
    }

    let account = cache.borrow().account_owned(&account_id).unwrap();

    let AccountAny::Margin(account) = account else {
        panic!("expected margin account");
    };

    let initial = if open_order { dec!(50) } else { dec!(0) };
    let expected_reserved = if calculated {
        initial + dec!(300)
    } else {
        dec!(750)
    };

    let expected_balances = vec![
        AccountBalance::new(
            money(dec!(1000)),
            money(expected_reserved),
            money(dec!(1000) - expected_reserved),
        ),
        balances[1],
    ];
    assert!(portfolio.is_initialized());
    assert_eq!(portfolio.net_position(&instrument.id()), dec!(1));
    assert_eq!(
        portfolio.unrealized_pnl(&instrument.id()),
        Some(money(dec!(0)))
    );
    assert_eq!(account.calculate_account_state, calculated);
    assert_eq!(
        account.balances().into_values().collect::<Vec<_>>(),
        expected_balances
    );
    assert_eq!(
        account
            .account_margins
            .values()
            .copied()
            .collect::<Vec<_>>(),
        margins
            .iter()
            .filter(|margin| margin.instrument_id.is_none())
            .copied()
            .collect::<Vec<_>>()
    );

    if calculated {
        assert_eq!(
            account.margin(&instrument.id()),
            Some(MarginBalance::new(
                money(initial),
                money(dec!(300)),
                Some(instrument.id()),
            ))
        );
    } else {
        assert_eq!(
            account.margins.values().copied().collect::<Vec<_>>(),
            vec![margins[1]]
        );
    }
}

#[rstest]
fn test_pending_quote_preserves_submitted_wallet_reservations(instrument_audusd: InstrumentAny) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();
    let account_id = AccountId::new("WALLET-001");
    let aud = Currency::AUD();
    let usd = Currency::USD();
    let balances = vec![
        AccountBalance::new(
            Money::from("10 AUD"),
            Money::zero(aud),
            Money::from("10 AUD"),
        ),
        AccountBalance::new(
            Money::from("100 USD"),
            Money::zero(usd),
            Money::from("100 USD"),
        ),
    ];
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(instrument_audusd.clone())
        .unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        None,
    );

    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Wallet,
        balances,
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        None,
    ));
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00000"),
        PositionId::new("P-WALLET-PENDING"),
    );
    let position = Position::new(&instrument_audusd, fill);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("2"))
        .build();
    let submitted = OrderEventAny::Submitted(order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        account_id,
        uuid4(),
    ));
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    cache.borrow_mut().update_order(&submitted).unwrap();
    portfolio.initialize_orders();
    portfolio.initialize_positions();
    portfolio.initialize_wallet_orders().unwrap();
    assert!(!portfolio.is_initialized());

    let reserved = AccountBalance::new(
        Money::from("10 AUD"),
        Money::from("2 AUD"),
        Money::from("8 AUD"),
    );

    assert_eq!(
        cache
            .borrow()
            .account_owned(&account_id)
            .unwrap()
            .balance(Some(aud))
            .copied(),
        Some(reserved)
    );

    let quote = QuoteTick::new(
        instrument_audusd.id(),
        Price::from("1.10000"),
        Price::from("1.10010"),
        Quantity::from("2"),
        Quantity::from("3"),
        1.into(),
        1.into(),
    );

    cache.borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let account = cache.borrow().account_owned(&account_id).unwrap();
    assert!(portfolio.is_initialized());
    assert!(!account.calculated_account_state());
    assert_eq!(account.balances().len(), 2);
    assert_eq!(account.balance(Some(aud)).copied(), Some(reserved));
    assert_eq!(
        account.balance(Some(usd)).copied(),
        Some(AccountBalance::new(
            Money::from("100 USD"),
            Money::zero(usd),
            Money::from("100 USD"),
        ))
    );
    assert_eq!(portfolio.net_position(&instrument_audusd.id()), dec!(1));
    assert_eq!(
        portfolio.unrealized_pnl(&instrument_audusd.id()),
        Some(Money::from("0.10 USD"))
    );
}

#[rstest]
fn test_pending_quote_preserves_reported_cash_reservations(instrument_audusd: InstrumentAny) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();
    let account_id = AccountId::new("SIM-001");

    let balance = AccountBalance::new(
        Money::from("1000 USD"),
        Money::from("37 USD"),
        Money::from("963 USD"),
    );

    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(instrument_audusd.clone())
        .unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        None,
    );

    let state = AccountState::new(
        account_id,
        AccountType::Cash,
        vec![balance],
        vec![],
        true,
        UUID4::new(),
        0.into(),
        0.into(),
        Some(Currency::USD()),
    );

    portfolio.update_account(&state);
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("100"),
        Price::from("1.00000"),
        PositionId::new("P-CASH-PENDING"),
    );
    let position = Position::new(&instrument_audusd, fill);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100"))
        .price(Price::from("1.00000"))
        .build();
    let accepted =
        TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::new("V-CASH-PENDING"));
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();
    portfolio.initialize_orders();
    portfolio.initialize_positions();
    assert!(!portfolio.is_initialized());

    let quote = QuoteTick::new(
        instrument_audusd.id(),
        Price::from("1.00100"),
        Price::from("1.00110"),
        Quantity::from("2"),
        Quantity::from("3"),
        1.into(),
        1.into(),
    );

    cache.borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);
    let account = cache.borrow().account_owned(&account_id).unwrap();
    assert!(portfolio.is_initialized());
    assert!(!account.calculated_account_state());
    assert_eq!(
        account.balances().into_values().collect::<Vec<_>>(),
        vec![balance]
    );
    assert_eq!(portfolio.net_position(&instrument_audusd.id()), dec!(100));
    assert_eq!(
        portfolio.unrealized_pnl(&instrument_audusd.id()),
        Some(Money::from("0.10 USD"))
    );
}

#[rstest]
fn test_initialize_positions_splits_margin_by_account_when_broker_routed(
    mut simple_cache: Cache,
    clock: VirtualClock,
) {
    let account_a = AccountId::new("IB-DUN433229");
    let account_b = AccountId::new("IB-DUN558814");
    let instrument = InstrumentAny::CurrencyPair(default_fx_ccy(
        Symbol::from("EUR/USD"),
        Some(Venue::new("IBIS")),
    ));
    let instrument_id = instrument.id();
    simple_cache.add_instrument(instrument.clone()).unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    portfolio.update_account(&get_margin_account(Some(account_a.as_str())));
    portfolio.update_account(&get_margin_account(Some(account_b.as_str())));
    for account_id in [account_a, account_b] {
        portfolio
            .cache()
            .borrow_mut()
            .account_mut(&account_id)
            .unwrap()
            .set_calculate_account_state(true);
    }

    for (account_id, position_id) in [(account_a, "P-A"), (account_b, "P-B")] {
        let fill = make_fill_for_account(
            &instrument,
            account_id,
            OrderSide::Buy,
            Quantity::from("100000"),
            Price::from("1.00000"),
            PositionId::new(position_id),
        );
        let position = Position::new(&instrument, fill);
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
    }

    let quote = get_quote_tick(&instrument, 1.0010, 1.0011, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    portfolio.initialize_positions();
    assert!(portfolio.is_initialized());

    let margin = |account_id: &AccountId| {
        let Some(AccountAny::Margin(account)) =
            portfolio.cache().borrow().account_owned(account_id)
        else {
            panic!("missing margin account {account_id}");
        };
        assert_eq!(account.margins.len(), 1);
        account.margin(&instrument_id).expect("instrument margin")
    };
    let expected = MarginBalance::new(
        Money::zero(Currency::USD()),
        Money::from("3000.00 USD"),
        Some(instrument_id),
    );
    assert_eq!(margin(&account_a), expected);
    assert_eq!(margin(&account_b), expected);
}

#[rstest]
fn test_initialize_orders_splits_initial_margin_by_account_when_broker_routed(
    mut simple_cache: Cache,
    clock: VirtualClock,
) {
    let account_a = AccountId::new("IB-DUN433229");
    let account_b = AccountId::new("IB-DUN558814");
    let instrument = InstrumentAny::CurrencyPair(default_fx_ccy(
        Symbol::from("EUR/USD"),
        Some(Venue::new("IBIS")),
    ));
    let instrument_id = instrument.id();
    simple_cache.add_instrument(instrument).unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    portfolio.update_account(&get_margin_account(Some(account_a.as_str())));
    portfolio.update_account(&get_margin_account(Some(account_b.as_str())));
    for account_id in [account_a, account_b] {
        portfolio
            .cache()
            .borrow_mut()
            .account_mut(&account_id)
            .unwrap()
            .set_calculate_account_state(true);
    }

    for (account_id, order_tag, venue_tag) in [
        (account_a, "O-BR-A", "V-BR-A"),
        (account_b, "O-BR-B", "V-BR-B"),
    ] {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(ClientOrderId::new(order_tag))
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100000"))
            .price(Price::from("1.00000"))
            .build();
        portfolio
            .cache()
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        let submitted = order_submitted(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            account_id,
            uuid4(),
        );
        portfolio
            .cache()
            .borrow_mut()
            .update_order(&OrderEventAny::Submitted(submitted))
            .unwrap();
        let accepted = order_accepted(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            account_id,
            VenueOrderId::new(venue_tag),
            uuid4(),
        );
        portfolio
            .cache()
            .borrow_mut()
            .update_order(&OrderEventAny::Accepted(accepted))
            .unwrap();
    }

    portfolio.initialize_orders();
    assert!(portfolio.is_initialized());

    let margin = |account_id: &AccountId| {
        let Some(AccountAny::Margin(account)) =
            portfolio.cache().borrow().account_owned(account_id)
        else {
            panic!("missing margin account {account_id}");
        };
        assert_eq!(account.margins.len(), 1);
        account.margin(&instrument_id).expect("instrument margin")
    };
    let expected = MarginBalance::new(
        Money::from("3000.00 USD"),
        Money::zero(Currency::USD()),
        Some(instrument_id),
    );
    assert_eq!(margin(&account_a), expected);
    assert_eq!(margin(&account_b), expected);
}

#[rstest]
fn test_wallet_submitted_market_sell_reserves_and_rebuilds_with_calculation_disabled(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("WALLET-001");
    let aud = Currency::AUD();
    let usd = Currency::USD();
    let instrument_id = instrument_audusd.id();
    simple_cache.add_instrument(instrument_audusd).unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Wallet,
        vec![
            AccountBalance::new(
                Money::from("10 AUD"),
                Money::zero(aud),
                Money::from("10 AUD"),
            ),
            AccountBalance::new(
                Money::from("100 USD"),
                Money::zero(usd),
                Money::from("100 USD"),
            ),
        ],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        None,
    ));

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("2"))
        .build();
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let submitted = order_submitted(
        order.trader_id(),
        order.strategy_id(),
        instrument_id,
        order.client_order_id(),
        account_id,
        uuid4(),
    );
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Submitted(submitted))
        .unwrap();

    portfolio.update_order(&OrderEventAny::Submitted(submitted));

    let account = portfolio
        .cache()
        .borrow()
        .account_owned(&account_id)
        .unwrap();
    assert!(!account.calculated_account_state());
    assert_eq!(
        account.balance_total(Some(aud)),
        Some(Money::from("10 AUD"))
    );
    assert_eq!(
        account.balance_locked(Some(aud)),
        Some(Money::from("2 AUD"))
    );
    assert_eq!(account.balance_free(Some(aud)), Some(Money::from("8 AUD")));

    {
        let cache = portfolio.cache();
        let mut cache = cache.borrow_mut();
        let mut account = cache.account_mut(&account_id).unwrap();
        let AccountAny::Wallet(wallet) = &mut *account else {
            panic!("Expected WalletAccount")
        };
        wallet.clear_balance_locked(instrument_id);
    }

    portfolio.initialize_wallet_orders().unwrap();

    let account = portfolio
        .cache()
        .borrow()
        .account_owned(&account_id)
        .unwrap();
    assert_eq!(
        account.balance_total(Some(aud)),
        Some(Money::from("10 AUD"))
    );
    assert_eq!(
        account.balance_locked(Some(aud)),
        Some(Money::from("2 AUD"))
    );
    assert_eq!(account.balance_free(Some(aud)), Some(Money::from("8 AUD")));
}

#[rstest]
fn test_initialize_wallet_orders_fails_when_debit_balance_is_missing(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("WALLET-001");
    let usd = Currency::USD();
    let instrument_id = instrument_audusd.id();
    simple_cache.add_instrument(instrument_audusd).unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Wallet,
        vec![AccountBalance::new(
            Money::from("100 USD"),
            Money::zero(usd),
            Money::from("100 USD"),
        )],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        None,
    ));

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("2"))
        .build();
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let submitted = order_submitted(
        order.trader_id(),
        order.strategy_id(),
        instrument_id,
        order.client_order_id(),
        account_id,
        uuid4(),
    );
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Submitted(submitted))
        .unwrap();

    let result = portfolio.initialize_wallet_orders();

    assert_eq!(
        result.unwrap_err().to_string(),
        format!(
            "cannot rebuild Wallet reservations for account {account_id} and instrument {instrument_id}"
        )
    );
    let account = portfolio
        .cache()
        .borrow()
        .account_owned(&account_id)
        .unwrap();
    assert_eq!(
        account.balance_total(Some(usd)),
        Some(Money::from("100 USD"))
    );
    assert_eq!(
        account.balance_locked(Some(usd)),
        Some(Money::from("0 USD"))
    );
    assert_eq!(
        account.balance_free(Some(usd)),
        Some(Money::from("100 USD"))
    );
}

const ORDERING_SYMBOLS: [&str; 6] = [
    "EUR/USD", "EUR/GBP", "EUR/CHF", "EUR/CAD", "EUR/AUD", "EUR/NZD",
];

// Instrument ids sort by symbol, so margin recalculation visits them in this sequence
// whichever order the cache was populated in, and `margins` records that sequence.
const ORDERING_MARGIN_SYMBOLS: [&str; 6] = [
    "EUR/AUD", "EUR/CAD", "EUR/CHF", "EUR/GBP", "EUR/NZD", "EUR/USD",
];

// The account reports only USD, so every other instrument quote currency carries a margin
// with no venue-reported balance behind it.
fn ordering_portfolio(reversed: bool) -> (Portfolio, AccountId, Vec<InstrumentAny>) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let account_id = AccountId::new("SIM-001");
    let mut symbols = ORDERING_SYMBOLS;
    if reversed {
        symbols.reverse();
    }

    let instruments: Vec<InstrumentAny> = symbols
        .iter()
        .map(|symbol| {
            InstrumentAny::CurrencyPair(default_fx_ccy(
                Symbol::from(*symbol),
                Some(Venue::test_default()),
            ))
        })
        .collect();

    let mut cache = Cache::new(None, None);
    for instrument in &instruments {
        cache.add_instrument(instrument.clone()).unwrap();
    }

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::new(RefCell::new(cache)),
        None,
    );
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::new(1_000_000.00, Currency::USD()),
            Money::zero(Currency::USD()),
            Money::new(1_000_000.00, Currency::USD()),
        )],
        Vec::new(),
        true,
        uuid4(),
        0.into(),
        0.into(),
        None,
    ));

    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    (portfolio, account_id, instruments)
}

fn margin_and_balance_order(
    portfolio: &Portfolio,
    account_id: &AccountId,
) -> (Vec<InstrumentId>, Vec<Currency>) {
    let cache = portfolio.cache();
    let cache = cache.borrow();
    let Some(AccountAny::Margin(account)) = cache.account_owned(account_id) else {
        panic!("margin account not found");
    };
    (
        account.margins.keys().copied().collect(),
        account.balances.keys().copied().collect(),
    )
}

fn order_after_initialize_positions(reversed: bool) -> (Vec<InstrumentId>, Vec<Currency>) {
    let (mut portfolio, account_id, instruments) = ordering_portfolio(reversed);

    for (i, instrument) in instruments.iter().enumerate() {
        let fill = make_fill_for_account(
            instrument,
            account_id,
            OrderSide::Buy,
            Quantity::from("100000"),
            Price::from("1.00000"),
            PositionId::new(format!("P-{i}")),
        );
        let position = Position::new(instrument, fill);
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();

        let quote = get_quote_tick(instrument, 1.0, 1.0, 1.0, 1.0);
        portfolio.cache().borrow_mut().add_quote(quote).unwrap();
        portfolio.update_quote_tick(&quote);
    }

    portfolio.initialize_positions();
    margin_and_balance_order(&portfolio, &account_id)
}

fn order_after_initialize_orders(reversed: bool) -> (Vec<InstrumentId>, Vec<Currency>) {
    let (mut portfolio, account_id, instruments) = ordering_portfolio(reversed);

    for (i, instrument) in instruments.iter().enumerate() {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(ClientOrderId::new(format!("O-{i}")))
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100000"))
            .price(Price::from("1.00000"))
            .build();
        portfolio
            .cache()
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        let submitted = order_submitted(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            account_id,
            uuid4(),
        );
        portfolio
            .cache()
            .borrow_mut()
            .update_order(&OrderEventAny::Submitted(submitted))
            .unwrap();
        let accepted = order_accepted(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            account_id,
            VenueOrderId::new(format!("V-{i}")),
            uuid4(),
        );
        portfolio
            .cache()
            .borrow_mut()
            .update_order(&OrderEventAny::Accepted(accepted))
            .unwrap();
    }

    portfolio.initialize_orders();
    margin_and_balance_order(&portfolio, &account_id)
}

// Repeated because each run builds its own cache and portfolio, so an `AHashSet` anywhere on
// the initialization path reseeds and reorders the margins the account records.
#[rstest]
#[case::orders(order_after_initialize_orders)]
#[case::positions(order_after_initialize_positions)]
fn test_initialization_recalculates_margins_in_instrument_id_order(
    #[case] initialize: fn(bool) -> (Vec<InstrumentId>, Vec<Currency>),
) {
    let expected_margins: Vec<InstrumentId> = ORDERING_MARGIN_SYMBOLS
        .iter()
        .map(|symbol| InstrumentId::new(Symbol::from(*symbol), Venue::test_default()))
        .collect();

    for run in 0..16 {
        for reversed in [false, true] {
            let (margins, balances) = initialize(reversed);
            assert_eq!(margins, expected_margins, "run {run} reversed {reversed}");
            assert_eq!(
                balances,
                vec![Currency::USD()],
                "run {run} reversed {reversed} materialized an unreported currency"
            );
        }
    }
}

#[rstest]
fn test_pending_tick_recovery_preserves_account_margins_when_broker_routed(
    mut simple_cache: Cache,
    clock: VirtualClock,
) {
    let account_a = AccountId::new("IB-DUN433229");
    let account_b = AccountId::new("IB-DUN558814");
    let eur = Currency::EUR();
    let instrument = InstrumentAny::CurrencyPair(default_fx_ccy(
        Symbol::from("EUR/USD"),
        Some(Venue::new("IBIS")),
    ));
    let instrument_id = instrument.id();
    simple_cache.add_instrument(instrument.clone()).unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    let account_state = |account_id| {
        AccountState::new(
            account_id,
            AccountType::Margin,
            vec![AccountBalance::new(
                Money::from("1000000 EUR"),
                Money::zero(eur),
                Money::from("1000000 EUR"),
            )],
            vec![],
            true,
            uuid4(),
            0.into(),
            0.into(),
            Some(eur),
        )
    };
    portfolio.update_account(&account_state(account_a));
    portfolio.update_account(&account_state(account_b));
    for account_id in [account_a, account_b] {
        portfolio
            .cache()
            .borrow_mut()
            .account_mut(&account_id)
            .unwrap()
            .set_calculate_account_state(true);
    }

    for (account_id, position_id, order_id, venue_order_id) in [
        (account_a, "P-PT-A", "O-PT-A", "V-PT-A"),
        (account_b, "P-PT-B", "O-PT-B", "V-PT-B"),
    ] {
        let fill = make_fill_for_account(
            &instrument,
            account_id,
            OrderSide::Buy,
            Quantity::from("100000"),
            Price::from("1.00000"),
            PositionId::new(position_id),
        );
        let position = Position::new(&instrument, fill);
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();

        let order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(ClientOrderId::new(order_id))
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100000"))
            .price(Price::from("1.00000"))
            .build();
        portfolio
            .cache()
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        let submitted = order_submitted(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            account_id,
            uuid4(),
        );
        portfolio
            .cache()
            .borrow_mut()
            .update_order(&OrderEventAny::Submitted(submitted))
            .unwrap();
        let accepted = order_accepted(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            account_id,
            VenueOrderId::new(venue_order_id),
            uuid4(),
        );
        portfolio
            .cache()
            .borrow_mut()
            .update_order(&OrderEventAny::Accepted(accepted))
            .unwrap();
    }

    portfolio.initialize_orders();
    portfolio.initialize_positions();
    assert!(!portfolio.is_initialized());

    let quote = get_quote_tick(&instrument, 1.0010, 1.0011, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let margins = [account_a, account_b].map(|account_id| {
        let account = portfolio
            .cache()
            .borrow()
            .account_owned(&account_id)
            .unwrap();
        let AccountAny::Margin(account) = account else {
            panic!("expected margin account");
        };
        let margin = account.margin(&instrument_id).unwrap();
        (margin.initial, margin.maintenance)
    });

    assert!(portfolio.is_initialized());
    assert!(
        margins
            .iter()
            .all(|(initial, _)| initial.as_decimal() > Decimal::ZERO)
    );
    assert!(
        margins
            .iter()
            .all(|(_, maintenance)| maintenance.as_decimal() > Decimal::ZERO)
    );
}

#[rstest]
fn test_order_fill_resolves_pnl_before_position_cached_when_broker_routed(
    mut simple_cache: Cache,
    clock: VirtualClock,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let account_id = AccountId::new("IB-DUN433229");
    let instrument = InstrumentAny::CurrencyPair(default_fx_ccy(
        Symbol::from("EUR/USD"),
        Some(Venue::new("IBIS")),
    ));
    let instrument_id = instrument.id();
    simple_cache.add_instrument(instrument.clone()).unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let quote = get_quote_tick(&instrument, 1.0010, 1.0011, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::new("P-FIRST-FILL"),
    );

    msgbus::send_order_event(
        MessagingSwitchboard::portfolio_update_order(),
        OrderEventAny::Filled(fill),
    );

    assert!(
        portfolio.unrealized_pnl(&instrument_id).is_some(),
        "first fill should resolve unrealized PnL via the order account",
    );
}

#[rstest]
fn test_equity_resolves_when_broker_routed_position_is_flat(
    mut simple_cache: Cache,
    clock: VirtualClock,
) {
    let account_id = AccountId::new("IB-DUN433229");
    let instrument = InstrumentAny::CurrencyPair(default_fx_ccy(
        Symbol::from("EUR/USD"),
        Some(Venue::new("IBIS")),
    ));
    simple_cache.add_instrument(instrument.clone()).unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));

    let quote = get_quote_tick(&instrument, 1.00010, 1.00011, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let open_fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::new("P-FLAT"),
    );
    let mut position = Position::new(&instrument, open_fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let close_fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Sell,
        Quantity::from("100000"),
        Price::from("1.00010"),
        PositionId::new("P-FLAT"),
    );
    position.apply(&close_fill);
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionClosed(get_close_position(
        &position,
    )));

    let equity = portfolio.equity(&Venue::new("IBIS"), None);
    assert!(
        !equity.is_empty(),
        "equity should resolve via the account that traded the now-flat venue",
    );
}

#[rstest]
fn test_net_position_when_no_positions_returns_zero(
    portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let result = portfolio.net_position(&instrument_audusd.id());
    assert_eq!(result, Decimal::ZERO);
}

#[rstest]
fn test_net_exposures_when_no_positions_returns_none(portfolio: Portfolio, venue: Venue) {
    let result = portfolio.net_exposures(&venue, None, None);
    assert!(result.is_none());
}

#[rstest]
fn test_is_net_long_when_no_positions_returns_false(
    portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let result = portfolio.is_net_long(&instrument_audusd.id());
    assert!(!result);
}

#[rstest]
fn test_is_net_short_when_no_positions_returns_false(
    portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let result = portfolio.is_net_short(&instrument_audusd.id());
    assert!(!result);
}

#[rstest]
fn test_is_net_flat_when_no_positions_returns_true(
    portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let result = portfolio.is_net_flat(&instrument_audusd.id());
    assert!(result);
}

#[rstest]
fn test_is_completely_net_flat_when_no_positions_returns_true(portfolio: Portfolio) {
    let result = portfolio.is_completely_net_flat();
    assert!(result);
}

#[rstest]
fn test_open_value_when_no_account_returns_none(portfolio: Portfolio, venue: Venue) {
    let result = portfolio.net_exposures(&venue, None, None);
    assert!(result.is_none());
}

#[rstest]
fn test_update_tick(mut portfolio: Portfolio, instrument_audusd: InstrumentAny) {
    let tick = get_quote_tick(&instrument_audusd, 1.25, 1.251, 1.0, 1.0);
    portfolio.update_quote_tick(&tick);
    assert!(portfolio.unrealized_pnl(&instrument_audusd.id()).is_none());
}

#[rstest]
fn test_reset_clears_initialized_flag(mut portfolio: Portfolio) {
    portfolio.initialize_orders();
    assert!(portfolio.is_initialized());

    portfolio.reset();
    assert!(!portfolio.is_initialized());
}

#[rstest]
fn test_order_topic_republishes_last_account_state_without_order_update(
    mut simple_cache: Cache,
    clock: VirtualClock,
    cash_account_state: AccountState,
    instrument_audusd: InstrumentAny,
) {
    use nautilus_common::msgbus::{MessageBus, TypedHandler, switchboard};

    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    portfolio.update_account(&cash_account_state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&cash_account_state.account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let captured = Rc::new(RefCell::new(Vec::<AccountState>::new()));
    let handler = TypedHandler::from({
        let captured = Rc::clone(&captured);
        move |event: &AccountState| {
            captured.borrow_mut().push(event.clone());
        }
    });
    msgbus::subscribe_account_state("events.account.*".into(), handler, Some(10));

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::new(50000.0, 0))
        .build();
    let accepted = OrderEventAny::Accepted(accept_order(&order));
    let topic = switchboard::get_event_order_topic(order.strategy_id());

    msgbus::publish_order_event(topic, &accepted);

    let captured = captured.borrow();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].account_id, cash_account_state.account_id);
    assert_eq!(captured[0].event_id, cash_account_state.event_id);
    assert_eq!(captured[0].ts_event, cash_account_state.ts_event);
}

#[rstest]
#[case(OrderEventAny::Submitted(OrderSubmitted::default()))]
#[case(OrderEventAny::Triggered(OrderTriggeredSpec::builder().account_id(AccountId::test_default()).build()))]
#[case(OrderEventAny::PendingUpdate(OrderPendingUpdate::default()))]
#[case(OrderEventAny::PendingCancel(OrderPendingCancel::default()))]
#[case(OrderEventAny::ModifyRejected(OrderModifyRejectedSpec::builder().account_id(AccountId::test_default()).build()))]
#[case(OrderEventAny::CancelRejected(OrderCancelRejectedSpec::builder().account_id(AccountId::test_default()).build()))]
#[case(OrderEventAny::FillVoided(OrderFillVoidedSpec::builder().build()))]
fn test_wallet_only_order_topic_does_not_republish_cash_account_state(
    simple_cache: Cache,
    clock: VirtualClock,
    cash_account_state: AccountState,
    #[case] event: OrderEventAny,
) {
    use nautilus_common::msgbus::{MessageBus, TypedHandler, switchboard};

    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    portfolio.update_account(&cash_account_state);
    assert_eq!(event.account_id(), Some(cash_account_state.account_id));

    let captured = Rc::new(RefCell::new(Vec::<AccountState>::new()));
    let handler = TypedHandler::from({
        let captured = Rc::clone(&captured);
        move |event: &AccountState| {
            captured.borrow_mut().push(event.clone());
        }
    });
    msgbus::subscribe_account_state("events.account.*".into(), handler, Some(10));

    let topic = switchboard::get_event_order_topic(event.strategy_id());
    msgbus::publish_order_event(topic, &event);

    assert!(captured.borrow().is_empty());
}

#[rstest]
#[case(OrderEventAny::Submitted(OrderSubmitted::default()))]
#[case(OrderEventAny::Triggered(OrderTriggeredSpec::builder().account_id(AccountId::test_default()).build()))]
#[case(OrderEventAny::PendingUpdate(OrderPendingUpdate::default()))]
#[case(OrderEventAny::PendingCancel(OrderPendingCancel::default()))]
#[case(OrderEventAny::ModifyRejected(OrderModifyRejectedSpec::builder().account_id(AccountId::test_default()).build()))]
#[case(OrderEventAny::CancelRejected(OrderCancelRejectedSpec::builder().account_id(AccountId::test_default()).build()))]
#[case(OrderEventAny::FillVoided(OrderFillVoidedSpec::builder().build()))]
fn test_wallet_order_topic_republishes_last_account_state(
    simple_cache: Cache,
    clock: VirtualClock,
    #[case] event: OrderEventAny,
) {
    use nautilus_common::msgbus::{MessageBus, TypedHandler, switchboard};

    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let account_id = AccountId::test_default();
    let usd = Currency::USD();
    let account_state = AccountState::new(
        account_id,
        AccountType::Wallet,
        vec![AccountBalance::new(
            Money::from("100 USD"),
            Money::zero(usd),
            Money::from("100 USD"),
        )],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        None,
    );
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    portfolio.update_account(&account_state);

    let captured = Rc::new(RefCell::new(Vec::<AccountState>::new()));
    let handler = TypedHandler::from({
        let captured = Rc::clone(&captured);
        move |event: &AccountState| {
            captured.borrow_mut().push(event.clone());
        }
    });
    msgbus::subscribe_account_state("events.account.*".into(), handler, Some(10));

    assert_eq!(event.account_id(), Some(account_id));
    let topic = switchboard::get_event_order_topic(event.strategy_id());
    msgbus::publish_order_event(topic, &event);

    assert_eq!(*captured.borrow(), vec![account_state]);
}

#[rstest]
fn test_order_endpoint_then_topic_publishes_account_state_once(
    mut simple_cache: Cache,
    clock: VirtualClock,
    cash_account_state: AccountState,
    instrument_audusd: InstrumentAny,
) {
    use nautilus_common::msgbus::{MessageBus, TypedHandler, switchboard};

    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    portfolio.update_account(&cash_account_state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&cash_account_state.account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let captured = Rc::new(RefCell::new(Vec::<AccountState>::new()));
    let handler = TypedHandler::from({
        let captured = Rc::clone(&captured);
        move |event: &AccountState| {
            captured.borrow_mut().push(event.clone());
        }
    });
    msgbus::subscribe_account_state("events.account.*".into(), handler, Some(10));

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::new(50000.0, 0))
        .build();
    let submitted = order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        cash_account_state.account_id,
        uuid4(),
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();
    let accepted = order_accepted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        cash_account_state.account_id,
        VenueOrderId::new("1"),
        uuid4(),
    );
    let accepted_event = OrderEventAny::Accepted(accepted);
    order.apply(accepted_event.clone()).unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, true)
        .unwrap();

    msgbus::send_order_event(
        MessagingSwitchboard::portfolio_update_order(),
        accepted_event.clone(),
    );
    let topic = switchboard::get_event_order_topic(order.strategy_id());
    msgbus::publish_order_event(topic, &accepted_event);

    let captured = captured.borrow();
    let account_last_event = portfolio
        .cache()
        .borrow()
        .account(&cash_account_state.account_id)
        .unwrap()
        .last_event()
        .unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].account_id, cash_account_state.account_id);
    assert_eq!(captured[0].event_id, account_last_event.event_id);
    assert_ne!(captured[0].event_id, cash_account_state.event_id);
}

#[rstest]
fn test_position_update_publishes_margin_account_state(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let account_id = AccountId::new("SIM-001");
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    let account_state = get_margin_account(Some(account_id.as_str()));
    portfolio.update_account(&account_state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let captured = Rc::new(RefCell::new(Vec::<AccountState>::new()));
    let handler = TypedHandler::from({
        let captured = Rc::clone(&captured);
        let cache = Rc::clone(portfolio.cache());
        move |event: &AccountState| {
            let cache = cache.borrow();
            let account = cache.account(&event.account_id).unwrap();
            assert_eq!(account.last_event().unwrap().event_id, event.event_id);
            captured.borrow_mut().push(event.clone());
        }
    });
    msgbus::subscribe_account_state("events.account.*".into(), handler, Some(20));

    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("100"),
        Price::from("1.00000"),
        PositionId::new("P-ACCOUNT-STATE"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let captured = captured.borrow();
    let account_last_event = portfolio
        .cache()
        .borrow()
        .account(&account_id)
        .unwrap()
        .last_event()
        .unwrap();

    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].account_id, account_id);
    assert_eq!(captured[0].event_id, account_last_event.event_id);
    assert!(
        captured[0]
            .margins
            .iter()
            .any(|margin| margin.instrument_id == Some(instrument_audusd.id()))
    );
}

#[rstest]
fn test_margin_fill_endpoint_then_position_publishes_account_state_once(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let account_id = AccountId::new("SIM-001");
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    let account_state = get_margin_account(Some(account_id.as_str()));
    portfolio.update_account(&account_state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let captured = Rc::new(RefCell::new(Vec::<AccountState>::new()));
    let handler = TypedHandler::from({
        let captured = Rc::clone(&captured);
        move |event: &AccountState| {
            captured.borrow_mut().push(event.clone());
        }
    });
    msgbus::subscribe_account_state("events.account.*".into(), handler, Some(10));

    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("100"),
        Price::from("1.00000"),
        PositionId::new("P-FILL-THEN-POSITION"),
    );
    msgbus::send_order_event(
        MessagingSwitchboard::portfolio_update_order(),
        OrderEventAny::Filled(fill.clone()),
    );

    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let captured = captured.borrow();
    let account_last_event = portfolio
        .cache()
        .borrow()
        .account(&account_id)
        .unwrap()
        .last_event()
        .unwrap();

    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].account_id, account_id);
    assert_eq!(captured[0].event_id, account_last_event.event_id);
}

#[rstest]
#[case::pnl_only(None, false)]
#[case::quantity_change(Some(dec!(-1)), true)]
fn test_margin_position_adjusted_recomputes_account_only_for_quantity_change(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
    #[case] quantity_change: Option<Decimal>,
    #[case] expect_recompute: bool,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let account_id = AccountId::new("SIM-001");
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    let captured = Rc::new(RefCell::new(Vec::<AccountState>::new()));
    let handler = TypedHandler::from({
        let captured = Rc::clone(&captured);
        move |event: &AccountState| {
            captured.borrow_mut().push(event.clone());
        }
    });
    msgbus::subscribe_account_state("events.account.*".into(), handler, Some(10));

    let account_state = get_margin_account(Some(account_id.as_str()));
    portfolio.update_account(&account_state);
    assert_eq!(
        captured.borrow().as_slice(),
        std::slice::from_ref(&account_state)
    );
    captured.borrow_mut().clear();
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("100"),
        Price::from("1.00000"),
        PositionId::new("P-ADJUSTED"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let adjustment = PositionAdjusted::new(
        position.trader_id,
        position.strategy_id,
        position.instrument_id,
        position.id,
        account_id,
        PositionAdjustmentType::Funding,
        quantity_change,
        Some(Money::from("-1 USD")),
        None,
        UUID4::new(),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    let events_before = portfolio
        .cache()
        .borrow()
        .account(&account_id)
        .unwrap()
        .event_count();
    portfolio.update_position(&PositionEvent::PositionAdjusted(adjustment));

    // PnL-only adjustments reuse the state already published; quantity changes create a new one
    let cache = portfolio.cache().borrow();
    let account = cache.account(&account_id).unwrap();
    let captured = captured.borrow();
    assert_eq!(captured.len(), usize::from(expect_recompute));
    if expect_recompute {
        assert_eq!(captured[0].event_id, account.last_event().unwrap().event_id);
        assert_ne!(captured[0].event_id, account_state.event_id);
    } else {
        assert_eq!(
            account.last_event().unwrap().event_id,
            account_state.event_id
        );
    }
    assert_eq!(
        account.event_count(),
        events_before + usize::from(expect_recompute)
    );
}

#[rstest]
#[case::margin(AccountType::Margin)]
#[case::cash(AccountType::Cash)]
fn test_pnl_only_adjustments_publish_each_account_state_once(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
    #[case] account_type: AccountType,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let account_id = AccountId::new("SIM-001");
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    let account_state = match account_type {
        AccountType::Margin => get_margin_account(Some(account_id.as_str())),
        _ => get_cash_account(Some(account_id.as_str())),
    };
    portfolio.update_account(&account_state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    // Two hedged positions, as a funding settlement adjusts each open position
    let positions: Vec<Position> = ["P-1", "P-2"]
        .into_iter()
        .map(|position_id| {
            let fill = make_fill_for_account(
                &instrument_audusd,
                account_id,
                OrderSide::Buy,
                Quantity::from("100"),
                Price::from("1.00000"),
                PositionId::new(position_id),
            );
            Position::new(&instrument_audusd, fill)
        })
        .collect();

    for position in &positions {
        portfolio
            .cache()
            .borrow_mut()
            .add_position(position, OmsType::Hedging)
            .unwrap();
    }

    let captured = Rc::new(RefCell::new(Vec::<AccountState>::new()));
    let handler = TypedHandler::from({
        let captured = Rc::clone(&captured);
        move |event: &AccountState| {
            captured.borrow_mut().push(event.clone());
        }
    });
    msgbus::subscribe_account_state("events.account.*".into(), handler, Some(10));

    let mut funding_state = account_state.clone();
    funding_state.event_id = UUID4::new();
    funding_state.ts_event = UnixNanos::from(1);
    funding_state.ts_init = UnixNanos::from(1);
    portfolio.update_account(&funding_state);
    assert_eq!(
        captured.borrow().as_slice(),
        std::slice::from_ref(&funding_state)
    );

    let adjust_all = |portfolio: &mut Portfolio| {
        for position in &positions {
            let adjustment = PositionAdjusted::new(
                position.trader_id,
                position.strategy_id,
                position.instrument_id,
                position.id,
                account_id,
                PositionAdjustmentType::Funding,
                None,
                Some(Money::from("-1 USD")),
                None,
                UUID4::new(),
                UnixNanos::from(1),
                UnixNanos::from(1),
            );
            portfolio.update_position(&PositionEvent::PositionAdjusted(adjustment));
        }
    };
    adjust_all(&mut portfolio);

    let published: Vec<_> = captured
        .borrow()
        .iter()
        .map(|state| state.event_id)
        .collect();
    assert_eq!(published, vec![funding_state.event_id]);

    // Adjustments without a new account state publish nothing
    adjust_all(&mut portfolio);

    assert_eq!(captured.borrow().len(), 1);
}

#[rstest]
fn test_cash_order_updates_use_event_account_orders(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    let account_a = AccountId::new("SIM-001");
    let account_b = AccountId::new("SIM-002");

    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );

    portfolio.update_account(&get_cash_account(Some(account_a.as_str())));
    portfolio.update_account(&get_cash_account(Some(account_b.as_str())));
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_a)
        .unwrap()
        .set_calculate_account_state(true);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_b)
        .unwrap()
        .set_calculate_account_state(true);

    let mut order_a = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(ClientOrderId::new("CASH-ORDER-A"))
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1"))
        .price(Price::from("1.00000"))
        .build();
    let mut order_b = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(ClientOrderId::new("CASH-ORDER-B"))
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2"))
        .price(Price::from("1.00000"))
        .build();

    portfolio
        .cache()
        .borrow_mut()
        .add_order(order_a.clone(), None, None, false)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order_b.clone(), None, None, false)
        .unwrap();

    let submitted_a = order_submitted(
        order_a.trader_id(),
        order_a.strategy_id(),
        order_a.instrument_id(),
        order_a.client_order_id(),
        account_a,
        uuid4(),
    );
    order_a = portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Submitted(submitted_a))
        .unwrap();
    let accepted_a = order_accepted(
        order_a.trader_id(),
        order_a.strategy_id(),
        order_a.instrument_id(),
        order_a.client_order_id(),
        account_a,
        VenueOrderId::new("CASH-VO-A"),
        uuid4(),
    );
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(accepted_a))
        .unwrap();

    let submitted_b = order_submitted(
        order_b.trader_id(),
        order_b.strategy_id(),
        order_b.instrument_id(),
        order_b.client_order_id(),
        account_b,
        uuid4(),
    );
    order_b = portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Submitted(submitted_b))
        .unwrap();
    let accepted_b = order_accepted(
        order_b.trader_id(),
        order_b.strategy_id(),
        order_b.instrument_id(),
        order_b.client_order_id(),
        account_b,
        VenueOrderId::new("CASH-VO-B"),
        uuid4(),
    );
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(accepted_b))
        .unwrap();

    portfolio.update_order(&OrderEventAny::Accepted(accepted_a));

    let account = portfolio
        .cache()
        .borrow()
        .account_owned(&account_a)
        .unwrap();
    let AccountAny::Cash(cash_account) = account else {
        panic!("expected cash account");
    };

    let balance_locked = cash_account.balance_locked(Some(Currency::USD())).unwrap();
    assert_eq!(balance_locked.as_decimal(), dec!(1.0));
}

#[rstest]
fn test_betting_order_updates_lock_back_liability(mut simple_cache: Cache, clock: VirtualClock) {
    let account_id = AccountId::new("BETTING-001");
    let gbp = Currency::GBP();
    let instrument = InstrumentAny::Betting(betting());

    simple_cache.add_instrument(instrument.clone()).unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );

    let balance_total = Money::from("1000.00 GBP");
    let balance_locked = Money::from("0.00 GBP");

    let account_state = AccountState::new(
        account_id,
        AccountType::Betting,
        vec![AccountBalance::new(
            balance_total,
            balance_locked,
            balance_total,
        )],
        Vec::new(),
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(gbp),
    );
    portfolio.update_account(&account_state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let order = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(ClientOrderId::new("BETTING-ORDER"))
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.00"))
        .price(Price::from("1.25"))
        .build();
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let submitted = order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        account_id,
        uuid4(),
    );
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Submitted(submitted))
        .unwrap();
    let accepted = order_accepted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        account_id,
        VenueOrderId::new("BETTING-VO"),
        uuid4(),
    );
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(accepted))
        .unwrap();

    portfolio.update_order(&OrderEventAny::Accepted(accepted));

    let account = portfolio
        .cache()
        .borrow()
        .account_owned(&account_id)
        .unwrap();

    let AccountAny::Betting(betting_account) = account else {
        panic!("expected betting account");
    };

    // A back stake of 10.00 at 1.25 locks 10.00 * (1.25 - 1) of liability
    assert_eq!(
        betting_account
            .balance_locked(Some(gbp))
            .unwrap()
            .as_decimal(),
        dec!(2.50)
    );
    assert_eq!(
        betting_account
            .balance_free(Some(gbp))
            .unwrap()
            .as_decimal(),
        dec!(997.50)
    );
}

#[rstest]
fn test_account_updates_use_event_account_orders_and_positions(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    let account_a = AccountId::new("SIM-001");
    let account_b = AccountId::new("SIM-002");

    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );

    portfolio.update_account(&get_margin_account(Some(account_a.as_str())));
    portfolio.update_account(&get_margin_account(Some(account_b.as_str())));
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_a)
        .unwrap()
        .set_calculate_account_state(true);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_b)
        .unwrap()
        .set_calculate_account_state(true);

    let mut order_a = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(ClientOrderId::new("ORDER-A"))
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100"))
        .price(Price::from("1.00000"))
        .build();
    let mut order_b = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(ClientOrderId::new("ORDER-B"))
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("50"))
        .price(Price::from("1.00000"))
        .build();

    portfolio
        .cache()
        .borrow_mut()
        .add_order(order_a.clone(), None, None, false)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order_b.clone(), None, None, false)
        .unwrap();

    let submitted_a = order_submitted(
        order_a.trader_id(),
        order_a.strategy_id(),
        order_a.instrument_id(),
        order_a.client_order_id(),
        account_a,
        uuid4(),
    );
    order_a = portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Submitted(submitted_a))
        .unwrap();
    let accepted_a = order_accepted(
        order_a.trader_id(),
        order_a.strategy_id(),
        order_a.instrument_id(),
        order_a.client_order_id(),
        account_a,
        VenueOrderId::new("VO-A"),
        uuid4(),
    );
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(accepted_a))
        .unwrap();

    let submitted_b = order_submitted(
        order_b.trader_id(),
        order_b.strategy_id(),
        order_b.instrument_id(),
        order_b.client_order_id(),
        account_b,
        uuid4(),
    );
    order_b = portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Submitted(submitted_b))
        .unwrap();
    let accepted_b = order_accepted(
        order_b.trader_id(),
        order_b.strategy_id(),
        order_b.instrument_id(),
        order_b.client_order_id(),
        account_b,
        VenueOrderId::new("VO-B"),
        uuid4(),
    );
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(accepted_b))
        .unwrap();

    portfolio.update_order(&OrderEventAny::Accepted(accepted_a));

    let fill_a = make_fill_for_account(
        &instrument_audusd,
        account_a,
        OrderSide::Buy,
        Quantity::from("100"),
        Price::from("1.00000"),
        PositionId::new("P-A-MARGIN"),
    );
    let fill_b = make_fill_for_account(
        &instrument_audusd,
        account_b,
        OrderSide::Buy,
        Quantity::from("50"),
        Price::from("1.00000"),
        PositionId::new("P-B-MARGIN"),
    );
    let position_a = Position::new(&instrument_audusd, fill_a);
    let position_b = Position::new(&instrument_audusd, fill_b);

    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position_a, OmsType::Hedging)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position_b, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(
        &position_a,
    )));

    let account = portfolio
        .cache()
        .borrow()
        .account_owned(&account_a)
        .unwrap();
    let AccountAny::Margin(margin_account) = account else {
        panic!("expected margin account");
    };

    let initial_margin = margin_account
        .initial_margins()
        .get(&instrument_audusd.id())
        .copied()
        .unwrap();
    let maintenance_margin = margin_account
        .maintenance_margins()
        .get(&instrument_audusd.id())
        .copied()
        .unwrap();

    assert_eq!(initial_margin.as_decimal(), dec!(3.0));
    assert_eq!(maintenance_margin.as_decimal(), dec!(3.0));
}

#[rstest]
fn test_cash_fill_endpoint_then_position_publishes_account_state_once(
    mut simple_cache: Cache,
    clock: VirtualClock,
    cash_account_state: AccountState,
    instrument_audusd: InstrumentAny,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let account_id = cash_account_state.account_id;
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    portfolio.update_account(&cash_account_state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);
    let initial_event_count = portfolio
        .cache()
        .borrow()
        .account(&account_id)
        .unwrap()
        .event_count();

    let captured = Rc::new(RefCell::new(Vec::<AccountState>::new()));
    let handler = TypedHandler::from({
        let captured = Rc::clone(&captured);
        move |event: &AccountState| {
            captured.borrow_mut().push(event.clone());
        }
    });
    msgbus::subscribe_account_state("events.account.*".into(), handler, Some(10));

    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00000"),
        PositionId::new("P-CASH-FILL-THEN-POSITION"),
    );
    msgbus::send_order_event(
        MessagingSwitchboard::portfolio_update_order(),
        OrderEventAny::Filled(fill.clone()),
    );

    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let captured = captured.borrow();
    let account = portfolio
        .cache()
        .borrow()
        .account_owned(&account_id)
        .unwrap();
    let account_last_event = account.last_event().unwrap();

    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].account_id, account_id);
    assert_eq!(captured[0].event_id, account_last_event.event_id);
    assert_eq!(account.event_count(), initial_event_count + 1);
}

#[rstest]
#[case::limit(OrderType::Limit)]
#[case::limit_if_touched(OrderType::LimitIfTouched)]
#[case::trailing_stop_limit(OrderType::TrailingStopLimit)]
fn test_rejected_endpoint_then_topic_republishes_existing_account_state_once(
    mut simple_cache: Cache,
    clock: VirtualClock,
    mut cash_account_state: AccountState,
    instrument_audusd: InstrumentAny,
    #[case] order_type: OrderType,
    #[values(AccountType::Cash, AccountType::Margin)] account_type: AccountType,
) {
    use nautilus_common::msgbus::{MessageBus, TypedHandler, switchboard};

    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );

    cash_account_state.account_type = account_type;
    portfolio.update_account(&cash_account_state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&cash_account_state.account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let captured = Rc::new(RefCell::new(Vec::<AccountState>::new()));
    let handler = TypedHandler::from({
        let captured = Rc::clone(&captured);
        move |event: &AccountState| {
            captured.borrow_mut().push(event.clone());
        }
    });
    msgbus::subscribe_account_state("events.account.*".into(), handler, Some(10));

    let mut order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::new(50000.0, 0))
        .trigger_price(Price::new(49000.0, 0))
        .limit_offset(dec!(0.1))
        .trailing_offset(dec!(0.1))
        .trailing_offset_type(TrailingOffsetType::Price)
        .build();
    let submitted = order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        cash_account_state.account_id,
        uuid4(),
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();
    let rejected = order_rejected_insufficient_margin(
        order.trader_id(),
        cash_account_state.account_id,
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        uuid4(),
    );
    let rejected_event = OrderEventAny::Rejected(rejected);
    order.apply(rejected_event.clone()).unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, true)
        .unwrap();

    msgbus::send_order_event(
        MessagingSwitchboard::portfolio_update_order(),
        rejected_event.clone(),
    );
    let topic = switchboard::get_event_order_topic(order.strategy_id());
    msgbus::publish_order_event(topic, &rejected_event);

    let captured = captured.borrow();
    assert_eq!(captured.as_slice(), &[cash_account_state]);
}

#[rstest]
#[case::single_currency(Some(Currency::USD()))]
#[case::multi_currency(None)]
fn test_cash_fill_exceeding_balance_records_error(
    mut portfolio: Portfolio,
    mut cash_account_state: AccountState,
    instrument_audusd: InstrumentAny,
    #[case] base_currency: Option<Currency>,
) {
    let account_id = cash_account_state.account_id;
    cash_account_state.base_currency = base_currency;
    portfolio.update_account(&cash_account_state);

    let cache = portfolio.cache();
    cache
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1000000.000"))
        .build();
    let submitted = TestOrderEventStubs::submitted(&order, account_id);

    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    let order = cache.borrow_mut().update_order(&submitted).unwrap();
    assert_eq!(portfolio.balance_error(), None);

    let fill = OrderFilledTestBuilder::new(&order, &instrument_audusd)
        .trade_id(TradeId::new("T-OVERDRAW"))
        .last_px(Price::from("2.00000"))
        .without_commission()
        .build();
    cache.borrow_mut().update_order(&fill).unwrap();
    let endpoint = MessagingSwitchboard::portfolio_update_order();
    msgbus::send_order_event(endpoint, fill);

    let cache = cache.borrow();
    let account = cache.account(&account_id).unwrap();

    assert_eq!(
        portfolio.balance_error(),
        Some(format!(
            "Cannot update cash account balance for fill T-OVERDRAW: Cash account balance would \
             become negative: -475000.00 USD (borrowing not allowed for {account_id})"
        ))
    );
    assert_eq!(
        account.balances().into_values().collect::<Vec<_>>(),
        cash_account_state.balances
    );
}

#[rstest]
fn test_update_orders_open_cash_account(
    mut portfolio: Portfolio,
    cash_account_state: AccountState,
    instrument_audusd: InstrumentAny,
) {
    portfolio.update_account(&cash_account_state);

    // Create Order
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::new(50000.0, 0))
        .build();

    portfolio
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let submitted = submit_order(&order);
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();
    portfolio.update_order(&OrderEventAny::Submitted(submitted));

    // ACCEPTED
    let accepted = accept_order(&order);
    order.apply(OrderEventAny::Accepted(accepted)).unwrap();
    portfolio.update_order(&OrderEventAny::Accepted(accepted));

    assert_eq!(
        portfolio
            .balances_locked(&Venue::test_default(), None)
            .get(&Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(25000.0)
    );
}

#[rstest]
fn test_update_order_without_account_state_restores_account(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    let account_state = AccountState::new(
        account_id,
        AccountType::Cash,
        vec![
            AccountBalance::new(
                Money::new(1_000_000.0, Currency::USD()),
                Money::zero(Currency::USD()),
                Money::new(1_000_000.0, Currency::USD()),
            ),
            AccountBalance::new(
                Money::new(100_000.0, Currency::EUR()),
                Money::zero(Currency::EUR()),
                Money::new(100_000.0, Currency::EUR()),
            ),
        ],
        vec![],
        true,
        uuid4(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::EUR()),
    );

    let mut account = AccountAny::from(account_state);
    account.set_calculate_account_state(true);
    let starting_balances = account.balances();

    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    simple_cache.add_account(account).unwrap();

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100000"))
        .price(Price::from("0.80000"))
        .build();

    simple_cache
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let submitted = submit_order(&order);
    order = simple_cache
        .update_order(&OrderEventAny::Submitted(submitted))
        .unwrap();
    let accepted = accept_order(&order);
    simple_cache
        .update_order(&OrderEventAny::Accepted(accepted))
        .unwrap();

    let cache = Rc::new(RefCell::new(simple_cache));
    let mut portfolio = Portfolio::new(Rc::new(RefCell::new(clock)), Rc::clone(&cache), None);

    portfolio.update_order(&OrderEventAny::Accepted(accepted));

    let cache_ref = cache.borrow();
    let cached = cache_ref.account(&account_id).unwrap();
    assert_eq!(cached.balances(), starting_balances);
    assert_eq!(
        cache_ref
            .account_for_venue(&Venue::test_default())
            .unwrap()
            .id(),
        account_id
    );
}

#[rstest]
fn test_update_order_filled_restores_account_before_unrealized_pnl(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_btcusdt: InstrumentAny,
) {
    let account_id = AccountId::new("BINANCE-01234");
    let account_state = get_margin_account(Some("BINANCE-01234"));
    let instrument_id = instrument_btcusdt.id();
    let venue = instrument_id.venue;

    let mut account = AccountAny::from(account_state);
    account.set_calculate_account_state(true);

    simple_cache.add_instrument(instrument_btcusdt).unwrap();
    simple_cache.add_account(account).unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::new(25_000.0, 1))
        .build();

    simple_cache
        .add_order(order.clone(), None, None, true)
        .unwrap();

    let cache = Rc::new(RefCell::new(simple_cache));
    let mut portfolio = Portfolio::new(Rc::new(RefCell::new(clock)), Rc::clone(&cache), None);
    let filled = build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        VenueOrderId::new("1"),
        account_id,
        TradeId::new("1"),
        order.order_side(),
        order.order_type(),
        order.quantity(),
        order.price().unwrap(),
        Currency::USDT(),
        LiquiditySide::Taker,
        Some(PositionId::new("P-001")),
        Some(Money::zero(Currency::USDT())),
    );

    portfolio.update_order(&OrderEventAny::Filled(filled));

    {
        let cache_ref = cache.borrow();
        assert!(cache_ref.account(&account_id).is_some());
        assert!(cache_ref.account_for_venue(&venue).is_some());
    }

    let removed_account = cache.borrow_mut().take_account(&account_id).unwrap();
    assert_eq!(removed_account.id(), account_id);
    assert_eq!(
        portfolio.unrealized_pnl(&instrument_id),
        Some(Money::zero(Currency::USDT()))
    );
}

#[rstest]
fn test_update_order_filled_without_cached_order_updates_account(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_btcusdt: InstrumentAny,
) {
    let account_id = AccountId::new("BINANCE-01234");
    let account_state = get_margin_account(Some("BINANCE-01234"));
    let instrument_id = instrument_btcusdt.id();

    let mut account = AccountAny::from(account_state);
    account.set_calculate_account_state(true);

    simple_cache.add_instrument(instrument_btcusdt).unwrap();
    simple_cache.add_account(account).unwrap();

    let cache = Rc::new(RefCell::new(simple_cache));
    let mut portfolio = Portfolio::new(Rc::new(RefCell::new(clock)), Rc::clone(&cache), None);
    let filled = build_order_filled(
        TraderId::test_default(),
        StrategyId::test_default(),
        instrument_id,
        ClientOrderId::new("LEG-1"),
        VenueOrderId::new("V-LEG-1"),
        account_id,
        TradeId::new("T-LEG-1"),
        OrderSide::Buy,
        OrderType::Market,
        Quantity::from("1.000"),
        Price::new(25_000.0, 1),
        Currency::USDT(),
        LiquiditySide::Taker,
        Some(PositionId::new("P-001")),
        Some(Money::zero(Currency::USDT())),
    );

    portfolio.update_order(&OrderEventAny::Filled(filled));

    assert!(cache.borrow().account(&account_id).is_some());
    assert_eq!(
        portfolio.unrealized_pnl(&instrument_id),
        Some(Money::zero(Currency::USDT()))
    );
}

#[rstest]
fn test_update_order_filled_spread_instrument_skips_balance_update(
    mut simple_cache: Cache,
    clock: VirtualClock,
) {
    let account_id = AccountId::new("BINANCE-01234");
    let account_state = get_margin_account(Some("BINANCE-01234"));
    let instrument = InstrumentAny::FuturesSpread(futures_spread_es());

    let mut account = AccountAny::from(account_state);
    account.set_calculate_account_state(true);
    let starting_usd = account.balance_total(Some(Currency::USD())).unwrap();

    simple_cache.add_instrument(instrument.clone()).unwrap();
    simple_cache.add_account(account).unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1"))
        .build();
    simple_cache
        .add_order(order.clone(), None, None, true)
        .unwrap();

    let cache = Rc::new(RefCell::new(simple_cache));
    let mut portfolio = Portfolio::new(Rc::new(RefCell::new(clock)), cache, None);
    let filled = build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::new("V-SPREAD-1"),
        account_id,
        TradeId::new("T-SPREAD-1"),
        order.order_side(),
        order.order_type(),
        Quantity::from("1"),
        Price::new(100.0, 2),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("P-SPREAD-1")),
        Some(Money::new(2.0, Currency::USD())),
    );

    portfolio.update_order(&OrderEventAny::Filled(filled));

    assert_eq!(usd_balance_total(&portfolio, account_id), starting_usd);
}

#[rstest]
fn test_update_order_fill_void_refreshes_net_position(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = account_id();
    portfolio.update_account(&get_margin_account(None));
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100"))
        .build();
    order
        .apply(OrderEventAny::Accepted(accept_order(&order)))
        .unwrap();
    let position_id = PositionId::new("P-FILL-VOID");
    let fill = build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.venue_order_id().unwrap(),
        account_id,
        TradeId::new("T-FILL-VOID"),
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::from("1.00000"),
        Currency::USD(),
        LiquiditySide::Maker,
        Some(position_id),
        Some(Money::from("2 USD")),
    );
    order.apply(OrderEventAny::Filled(fill.clone())).unwrap();
    let position = Position::new(&instrument_audusd, fill.clone());
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order, None, None, true)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let fill_voided = OrderFillVoidedSpec::builder()
        .trader_id(fill.trader_id)
        .strategy_id(fill.strategy_id)
        .instrument_id(fill.instrument_id)
        .client_order_id(fill.client_order_id)
        .venue_order_id(fill.venue_order_id)
        .account_id(fill.account_id)
        .trade_id(fill.trade_id)
        .voided_qty(Quantity::from("50"))
        .commission_voided(Money::from("1 USD"))
        .order_side(fill.order_side)
        .order_type(fill.order_type)
        .last_px(fill.last_px)
        .currency(fill.currency)
        .liquidity_side(fill.liquidity_side)
        .position_id(position_id)
        .build();
    let event = OrderEventAny::FillVoided(fill_voided.clone());
    portfolio.cache().borrow_mut().update_order(&event).unwrap();
    let mut corrected = position;
    corrected
        .apply_fill_void(
            fill_voided,
            Quantity::from("50"),
            Some(Money::from("1 USD")),
        )
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&corrected)
        .unwrap();

    portfolio.update_order(&event);

    assert_eq!(portfolio.net_position(&instrument_audusd.id()), dec!(50));
    assert_eq!(
        portfolio
            .cache()
            .borrow()
            .position(&position_id)
            .unwrap()
            .quantity,
        Quantity::from("50")
    );
}

#[rstest]
fn test_update_orders_open_margin_account(
    mut portfolio: Portfolio,
    instrument_btcusdt: InstrumentAny,
) {
    let account_state = get_margin_account(Some("BINANCE-01234"));
    portfolio.update_account(&account_state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_state.account_id)
        .unwrap()
        .set_calculate_account_state(true);

    // Create Order
    let order1 = OrderTestBuilder::new(OrderType::StopMarket)
        .client_order_id(ClientOrderId::new("O-001"))
        .instrument_id(instrument_btcusdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100.000"))
        .price(Price::new(55.0, 1))
        .trigger_price(Price::new(35.0, 1))
        .build();

    let order2 = OrderTestBuilder::new(OrderType::StopMarket)
        .client_order_id(ClientOrderId::new("O-002"))
        .instrument_id(instrument_btcusdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1000.000"))
        .price(Price::new(45.0, 1))
        .trigger_price(Price::new(30.0, 1))
        .build();

    portfolio
        .cache()
        .borrow_mut()
        .add_order(order1.clone(), None, None, true)
        .unwrap();

    portfolio
        .cache()
        .borrow_mut()
        .add_order(order2, None, None, true)
        .unwrap();

    let submitted = order_submitted(
        order1.trader_id(),
        order1.strategy_id(),
        order1.instrument_id(),
        order1.client_order_id(),
        AccountId::new("BINANCE-01234"),
        uuid4(),
    );
    let order1 = portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Submitted(submitted))
        .unwrap();

    // Push status to Accepted
    let accepted = order_accepted(
        order1.trader_id(),
        order1.strategy_id(),
        order1.instrument_id(),
        order1.client_order_id(),
        AccountId::new("BINANCE-01234"),
        VenueOrderId::new("1"),
        uuid4(),
    );
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(accepted))
        .unwrap();

    let last = get_quote_tick(&instrument_btcusdt, 25001.0, 25002.0, 15.0, 12.0);
    portfolio.update_quote_tick(&last);
    portfolio.initialize_orders();

    let margins = portfolio.instrument_initial_margins(&Venue::from("BINANCE"), None);
    assert_eq!(
        margins,
        IndexMap::from([(instrument_btcusdt.id(), Money::from("3.50000000 USDT"))])
    );
}

#[rstest]
fn test_order_accept_updates_margin_init(
    mut portfolio: Portfolio,
    instrument_btcusdt: InstrumentAny,
) {
    let account_state = get_margin_account(Some("BINANCE-01234"));
    portfolio.update_account(&account_state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_state.account_id)
        .unwrap()
        .set_calculate_account_state(true);

    // Create Order
    let order = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(ClientOrderId::new("55"))
        .instrument_id(instrument_btcusdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100.0"))
        .price(Price::new(5.0, 0))
        .build();

    portfolio
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, true)
        .unwrap();

    let submitted = order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        AccountId::new("BINANCE-01234"),
        uuid4(),
    );
    let order = portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Submitted(submitted))
        .unwrap();

    let accepted = order_accepted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        AccountId::new("BINANCE-01234"),
        VenueOrderId::new("1"),
        uuid4(),
    );
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(accepted))
        .unwrap();

    portfolio.initialize_orders();

    let margins = portfolio.instrument_initial_margins(&Venue::from("BINANCE"), None);
    assert_eq!(
        margins,
        IndexMap::from([(instrument_btcusdt.id(), Money::from("0.50000000 USDT"))])
    );
}

#[rstest]
#[case::stop_limit(OrderType::StopLimit)]
#[case::limit_if_touched(OrderType::LimitIfTouched)]
#[case::trailing_stop_limit(OrderType::TrailingStopLimit)]
fn test_order_rejected_after_trigger_releases_reservation(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    #[case] order_type: OrderType,
    #[values(AccountType::Cash, AccountType::Margin)] account_type: AccountType,
) {
    let account_id = AccountId::from("SIM-001");
    let usd = Currency::USD();
    let balance = Money::from("1000.00 USD");
    portfolio.update_account(&AccountState::new(
        account_id,
        account_type,
        vec![AccountBalance::new(balance, Money::zero(usd), balance)],
        vec![],
        true,
        UUID4::new(),
        0.into(),
        0.into(),
        Some(usd),
    ));
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100"))
        .price(Price::from("2.00000"))
        .trigger_price(Price::from("1.90000"))
        .post_only(true)
        .limit_offset(dec!(0.1))
        .trailing_offset(dec!(0.1))
        .trailing_offset_type(TrailingOffsetType::Price)
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("V-001"));
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&accepted)
        .unwrap();
    msgbus::send_order_event(MessagingSwitchboard::portfolio_update_order(), accepted);

    let locked = if account_type == AccountType::Cash {
        Money::from("200.00 USD")
    } else {
        Money::from("6.00 USD")
    };

    assert_eq!(
        portfolio.balances_locked(&Venue::from("SIM"), Some(&account_id)),
        IndexMap::from([(usd, locked)]),
    );

    let triggered = OrderTriggeredSpec::builder()
        .instrument_id(instrument_audusd.id())
        .client_order_id(order.client_order_id())
        .account_id(account_id)
        .venue_order_id(VenueOrderId::from("V-001"))
        .build();
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Triggered(triggered))
        .unwrap();
    let rejected = OrderRejectedSpec::builder()
        .instrument_id(instrument_audusd.id())
        .client_order_id(order.client_order_id())
        .account_id(account_id)
        .due_post_only(true)
        .build();
    let event = OrderEventAny::Rejected(rejected);
    let order = portfolio.cache().borrow_mut().update_order(&event).unwrap();
    msgbus::send_order_event(
        MessagingSwitchboard::portfolio_update_order(),
        event.clone(),
    );
    let topic = nautilus_common::msgbus::switchboard::get_event_order_topic(order.strategy_id());
    msgbus::publish_order_event(topic, &event);

    let cache = portfolio.cache().borrow();
    let account = cache.account(&account_id).unwrap();
    assert!(order.is_closed());
    assert_eq!(
        account.balances(),
        IndexMap::from([(usd, AccountBalance::new(balance, Money::zero(usd), balance))]),
    );
    assert!(
        portfolio
            .instrument_initial_margins(&Venue::from("SIM"), Some(&account_id))
            .is_empty(),
    );
}

#[rstest]
fn test_margin_fills_update_initial_margin_and_deduct_commissions(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let account_id = AccountId::new("SIM-001");
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100"))
        .price(Price::from("1.00000"))
        .build();
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let submitted = order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        account_id,
        uuid4(),
    );
    let accepted = order_accepted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        account_id,
        VenueOrderId::new("1"),
        uuid4(),
    );

    let fill = |trade_id: &str, quantity: &str, commission: &str| {
        OrderEventAny::Filled(build_order_filled(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            VenueOrderId::new("1"),
            account_id,
            TradeId::new(trade_id),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from(quantity),
            Price::from("1.00000"),
            Currency::USD(),
            LiquiditySide::Maker,
            Some(PositionId::new("P-001")),
            Some(Money::from(commission)),
        ))
    };

    for event in [
        OrderEventAny::Submitted(submitted),
        OrderEventAny::Accepted(accepted),
        fill("1", "40", "0.25 USD"),
    ] {
        portfolio.cache().borrow_mut().update_order(&event).unwrap();
        msgbus::send_order_event(MessagingSwitchboard::portfolio_update_order(), event);
    }

    let margins = portfolio.instrument_initial_margins(&Venue::from("SIM"), None);
    assert_eq!(
        margins,
        IndexMap::from([(instrument_audusd.id(), Money::from("1.80 USD"))])
    );

    let usd_balance = || {
        portfolio
            .cache()
            .borrow()
            .account(&account_id)
            .unwrap()
            .balance(Some(Currency::USD()))
            .copied()
            .unwrap()
    };

    assert_eq!(
        usd_balance(),
        AccountBalance::new(
            Money::from("9.75 USD"),
            Money::from("1.80 USD"),
            Money::from("7.95 USD"),
        ),
    );

    let filled = fill("2", "60", "0.50 USD");
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&filled)
        .unwrap();
    msgbus::send_order_event(MessagingSwitchboard::portfolio_update_order(), filled);

    assert!(
        portfolio
            .instrument_initial_margins(&Venue::from("SIM"), None)
            .is_empty()
    );
    assert_eq!(
        usd_balance(),
        AccountBalance::new(
            Money::from("9.25 USD"),
            Money::zero(Currency::USD()),
            Money::from("9.25 USD"),
        ),
    );
}

#[rstest]
fn test_initialize_orders_missing_instrument_preserves_account(mut portfolio: Portfolio) {
    let state = get_cash_account(None);
    portfolio.update_account(&state);
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(InstrumentId::from("MISSING.SIM"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2.00"))
        .price(Price::from("0.75"))
        .build();
    let accepted =
        TestOrderEventStubs::accepted(&order, state.account_id, VenueOrderId::from("V-MISSING"));
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&accepted)
        .unwrap();

    portfolio.initialize_orders();

    assert!(!portfolio.is_initialized());
    portfolio.initialize_positions();

    let cache = portfolio.cache().borrow();
    let account = cache.account(&state.account_id).unwrap();
    assert!(!portfolio.is_initialized());
    assert_eq!(
        account.balances().into_values().collect::<Vec<_>>(),
        state.balances,
    );
}

#[rstest]
#[case::cash(AccountType::Cash, "120.00 USD", "320.00 USD")]
#[case::margin(AccountType::Margin, "3.60 USD", "9.60 USD")]
fn test_initialize_orders_recovers_missing_instrument_without_skipping_orders(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
    instrument_gbpusd: InstrumentAny,
    #[case] account_type: AccountType,
    #[case] expected_initial: &str,
    #[case] expected_final: &str,
) {
    simple_cache
        .add_instrument(instrument_gbpusd.clone())
        .unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );

    let account_id = AccountId::from("SIM-001");
    let usd = Currency::USD();
    let total = Money::from("1000.00 USD");
    portfolio.update_account(&AccountState::new(
        account_id,
        account_type,
        vec![AccountBalance::new(total, Money::zero(usd), total)],
        vec![],
        true,
        UUID4::new(),
        0.into(),
        0.into(),
        Some(usd),
    ));
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    for (instrument, quantity, price, id) in [
        (&instrument_audusd, "100", "2.00000", "AUD"),
        (&instrument_gbpusd, "200", "0.60000", "GBP"),
    ] {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(ClientOrderId::new(format!("O-{id}")))
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from(quantity))
            .price(Price::from(price))
            .build();
        let accepted =
            TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::new(format!("V-{id}")));
        portfolio
            .cache()
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        portfolio
            .cache()
            .borrow_mut()
            .update_order(&accepted)
            .unwrap();
    }

    portfolio.initialize_orders();
    portfolio.initialize_positions();

    let initial = Money::from(expected_initial);
    let balance = AccountBalance::new(total, initial, total - initial);
    assert!(!portfolio.is_initialized());
    assert_eq!(
        portfolio
            .cache()
            .borrow()
            .account(&account_id)
            .unwrap()
            .balances(),
        IndexMap::from([(usd, balance)]),
    );

    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument_audusd.clone())
        .unwrap();

    let quote = QuoteTick::new(
        instrument_audusd.id(),
        Price::from("1.90000"),
        Price::from("2.10000"),
        Quantity::from("1"),
        Quantity::from("1"),
        1.into(),
        1.into(),
    );

    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let locked = Money::from(expected_final);
    let balance = AccountBalance::new(total, locked, total - locked);
    assert!(portfolio.is_initialized());
    assert_eq!(
        portfolio
            .cache()
            .borrow()
            .account(&account_id)
            .unwrap()
            .balances(),
        IndexMap::from([(usd, balance)]),
    );
    assert_eq!(
        portfolio.instrument_initial_margins(&Venue::from("SIM"), Some(&account_id)),
        if account_type == AccountType::Margin {
            IndexMap::from([
                (instrument_gbpusd.id(), initial),
                (instrument_audusd.id(), locked - initial),
            ])
        } else {
            IndexMap::new()
        },
    );
}

#[rstest]
#[case::live_without_orders(true, false)]
#[case::direct_without_orders(false, false)]
#[case::live_with_orders(true, true)]
fn test_initialize_positions_waits_for_prices_after_position_event(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    #[values(AccountType::Cash, AccountType::Margin)] account_type: AccountType,
    #[case] initialize_orders: bool,
    #[case] has_order: bool,
) {
    let account_id = AccountId::from("SIM-001");
    let usd = Currency::USD();
    let balance = Money::from("1000.00 USD");
    portfolio.update_account(&AccountState::new(
        account_id,
        account_type,
        vec![AccountBalance::new(balance, Money::zero(usd), balance)],
        vec![],
        true,
        UUID4::new(),
        0.into(),
        0.into(),
        Some(usd),
    ));
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("100"),
        Price::from("1.00000"),
        PositionId::from("P-UNPRICED-STARTUP"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    if has_order {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_audusd.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100"))
            .price(Price::from("1.00000"))
            .build();
        let accepted =
            TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("V-001"));
        portfolio
            .cache()
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        portfolio
            .cache()
            .borrow_mut()
            .update_order(&accepted)
            .unwrap();
    }

    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));
    if initialize_orders {
        portfolio.initialize_orders();
    }

    portfolio.initialize_positions();

    assert!(!portfolio.is_initialized());
    assert_eq!(portfolio.unrealized_pnl(&instrument_audusd.id()), None);

    let quote = QuoteTick::new(
        instrument_audusd.id(),
        Price::from("1.12500"),
        Price::from("1.12510"),
        Quantity::from("2"),
        Quantity::from("3"),
        1.into(),
        1.into(),
    );

    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    assert!(portfolio.is_initialized());
    assert_eq!(portfolio.net_position(&instrument_audusd.id()), dec!(100));
    assert_eq!(
        portfolio.unrealized_pnl(&instrument_audusd.id()),
        Some(Money::from("12.50 USD")),
    );
}

#[rstest]
#[case::cash(AccountType::Cash, "100.00 GBP")]
#[case::margin(AccountType::Margin, "3.00 GBP")]
fn test_initialize_orders_retries_after_position_initialization(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    instrument_gbpusd: InstrumentAny,
    #[case] account_type: AccountType,
    #[case] expected_locked: &str,
) {
    let account_id = AccountId::from("SIM-001");
    let gbp = Currency::GBP();
    let balance = Money::from("1000.00 GBP");
    portfolio.update_account(&AccountState::new(
        account_id,
        account_type,
        vec![AccountBalance::new(balance, Money::zero(gbp), balance)],
        vec![],
        true,
        UUID4::new(),
        0.into(),
        0.into(),
        Some(gbp),
    ));
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100"))
        .price(Price::from("2.00000"))
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("V-001"));
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&accepted)
        .unwrap();

    portfolio.initialize_orders();
    assert!(!portfolio.is_initialized());
    portfolio.initialize_positions();
    assert!(!portfolio.is_initialized());

    for instrument in [&instrument_gbpusd, &instrument_audusd] {
        let quote = get_quote_tick(instrument, 2.0, 2.0, 1.0, 1.0);
        portfolio.cache().borrow_mut().add_quote(quote).unwrap();
        portfolio.update_quote_tick(&quote);
    }

    let locked = Money::from(expected_locked);
    let expected_balance = AccountBalance::new(balance, locked, balance - locked);
    let cache = portfolio.cache().borrow();
    let account = cache.account(&account_id).unwrap();
    assert!(portfolio.is_initialized());
    assert_eq!(
        account.balances(),
        IndexMap::from([(gbp, expected_balance)])
    );
    assert_eq!(
        portfolio.instrument_initial_margins(&Venue::from("SIM"), Some(&account_id)),
        if account_type == AccountType::Margin {
            IndexMap::from([(instrument_audusd.id(), locked)])
        } else {
            IndexMap::new()
        },
    );
}

#[rstest]
fn test_initialize_orders_retries_after_account_arrives(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::from("SIM-001");
    let usd = Currency::USD();
    let total = Money::from("1000.00 USD");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100"))
        .price(Price::from("2.00000"))
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("V-001"));
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&accepted)
        .unwrap();

    portfolio.initialize_orders();
    portfolio.initialize_positions();
    assert!(!portfolio.is_initialized());

    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(total, Money::zero(usd), total)],
        vec![],
        true,
        UUID4::new(),
        0.into(),
        0.into(),
        Some(usd),
    ));
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);
    let quote = get_quote_tick(&instrument_audusd, 2.0, 2.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let expected = AccountBalance::new(total, Money::from("200.00 USD"), Money::from("800.00 USD"));
    let cache = portfolio.cache().borrow();
    let account = cache.account(&account_id).unwrap();
    assert_eq!(account.balances(), IndexMap::from([(usd, expected)]));
    assert!(portfolio.is_initialized());
}

#[rstest]
#[case::cash(AccountType::Cash, "100.00 GBP")]
#[case::margin(AccountType::Margin, "3.00 GBP")]
fn test_pending_order_retry_preserves_reported_cash_balances(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    instrument_gbpusd: InstrumentAny,
    #[case] account_type: AccountType,
    #[case] expected_locked: &str,
) {
    let reported_id = AccountId::from("SIM-001");
    let calculated_id = AccountId::from("SIM-002");

    let reported_balance = AccountBalance::new(
        Money::from("1000.00 USD"),
        Money::from("17.00 USD"),
        Money::from("983.00 USD"),
    );

    let calculated_total = Money::from("2000.00 GBP");

    for (account_id, account_type, base_currency, balance, calculated) in [
        (
            reported_id,
            AccountType::Cash,
            Currency::USD(),
            reported_balance,
            false,
        ),
        (
            calculated_id,
            account_type,
            Currency::GBP(),
            AccountBalance::new(
                calculated_total,
                Money::zero(Currency::GBP()),
                calculated_total,
            ),
            true,
        ),
    ] {
        portfolio.update_account(&AccountState::new(
            account_id,
            account_type,
            vec![balance],
            vec![],
            true,
            UUID4::new(),
            0.into(),
            0.into(),
            Some(base_currency),
        ));
        portfolio
            .cache()
            .borrow_mut()
            .account_mut(&account_id)
            .unwrap()
            .set_calculate_account_state(calculated);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(ClientOrderId::new(format!("O-{account_id}")))
            .instrument_id(instrument_audusd.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("100"))
            .price(Price::from("2.00000"))
            .build();
        let accepted = TestOrderEventStubs::accepted(
            &order,
            account_id,
            VenueOrderId::new(format!("V-{account_id}")),
        );
        portfolio
            .cache()
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        portfolio
            .cache()
            .borrow_mut()
            .update_order(&accepted)
            .unwrap();
    }

    portfolio.initialize_orders();
    portfolio.initialize_positions();

    for instrument in [&instrument_gbpusd, &instrument_audusd] {
        let quote = get_quote_tick(instrument, 2.0, 2.0, 1.0, 1.0);
        portfolio.cache().borrow_mut().add_quote(quote).unwrap();
        portfolio.update_quote_tick(&quote);
    }

    let locked = Money::from(expected_locked);
    let calculated_balance =
        AccountBalance::new(calculated_total, locked, calculated_total - locked);
    let cache = portfolio.cache().borrow();
    assert_eq!(
        cache.account(&reported_id).unwrap().balances(),
        IndexMap::from([(Currency::USD(), reported_balance)]),
    );
    assert_eq!(
        cache.account(&calculated_id).unwrap().balances(),
        IndexMap::from([(Currency::GBP(), calculated_balance)]),
    );
    assert!(portfolio.is_initialized());
}

#[rstest]
#[case::buy(OrderSide::Buy, "1.80 USD", "454.9890 USD")]
#[case::sell(OrderSide::Sell, "0.00 USD", "456.7890 USD")]
fn test_initialize_orders_preserves_reported_cash_balances(
    #[values(
        InstrumentAny::BinaryOption(BinaryOption {
            currency: Currency::USD(),
            ..binary_option()
        }),
        InstrumentAny::Equity(equity_aapl())
    )]
    instrument: InstrumentAny,
    #[case] side: OrderSide,
    #[case] locked: &str,
    #[case] free: &str,
    #[values(None, Some(Currency::USD()))] base_currency: Option<Currency>,
) {
    let account_id_reported = AccountId::from("POLYMARKET-001");
    let account_id_calculated = AccountId::from("POLYMARKET-002");
    let money = |value| Money::from_str_exact(value).unwrap();
    let reported_balances = vec![
        AccountBalance::new(
            money("123.4567 USD"),
            money("7.8901 USD"),
            money("115.5666 USD"),
        ),
        AccountBalance::new(
            money("234.5678 EUR"),
            money("9.0123 EUR"),
            money("225.5555 EUR"),
        ),
    ];
    let calculated_balances = vec![
        AccountBalance::new(
            money("456.7890 USD"),
            money("12.3456 USD"),
            money("444.4434 USD"),
        ),
        AccountBalance::new(
            money("678.9012 EUR"),
            money("3.4567 EUR"),
            money("675.4445 EUR"),
        ),
    ];
    let mut cache = Cache::new(None, None);
    cache.add_instrument(instrument.clone()).unwrap();
    let cache = Rc::new(RefCell::new(cache));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut portfolio = Portfolio::new(clock, Rc::clone(&cache), None);

    for (account_id, calculate_account_state, balances, qty) in [
        (account_id_reported, false, &reported_balances, "1.25"),
        (account_id_calculated, true, &calculated_balances, "3.00"),
    ] {
        let state = AccountState::new(
            account_id,
            AccountType::Cash,
            balances.clone(),
            vec![],
            true,
            UUID4::new(),
            0.into(),
            0.into(),
            base_currency,
        );
        portfolio.update_account(&state);
        cache
            .borrow_mut()
            .account_mut(&account_id)
            .unwrap()
            .set_calculate_account_state(calculate_account_state);

        let order = OrderTestBuilder::new(OrderType::Limit)
            .client_order_id(ClientOrderId::new(format!("O-{account_id}")))
            .instrument_id(instrument.id())
            .side(side)
            .quantity(Quantity::from(qty))
            .price(Price::from("0.60"))
            .build();
        let accepted = TestOrderEventStubs::accepted(
            &order,
            account_id,
            VenueOrderId::new(format!("V-{account_id}")),
        );
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        cache.borrow_mut().update_order(&accepted).unwrap();
    }

    let expected_calculated = vec![
        AccountBalance::new(money("456.7890 USD"), money(locked), money(free)),
        calculated_balances[1],
    ];

    for _ in 0..2 {
        portfolio.initialize_orders();

        let cache = cache.borrow();
        let reported = cache.account(&account_id_reported).unwrap();
        let calculated = cache.account(&account_id_calculated).unwrap();
        assert!(portfolio.is_initialized());
        assert!(!reported.calculated_account_state());
        assert!(calculated.calculated_account_state());
        assert_eq!(
            reported.balances().into_values().collect::<Vec<_>>(),
            reported_balances,
        );
        assert_eq!(
            calculated.balances().into_values().collect::<Vec<_>>(),
            expected_calculated,
        );
    }
}

#[rstest]
fn test_initialize_orders_rebuilds_reported_betting_liability(
    mut simple_cache: Cache,
    clock: VirtualClock,
    betting_account_state: AccountState,
) {
    let instrument = InstrumentAny::Betting(betting());
    let account_id = betting_account_state.account_id;
    simple_cache.add_instrument(instrument.clone()).unwrap();
    let cache = Rc::new(RefCell::new(simple_cache));
    let mut portfolio = Portfolio::new(Rc::new(RefCell::new(clock)), Rc::clone(&cache), None);
    portfolio.update_account(&betting_account_state);
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.00"))
        .price(Price::from("1.25"))
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("V-001"));
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    cache.borrow_mut().update_order(&accepted).unwrap();

    portfolio.initialize_orders();

    let cache = cache.borrow();
    let account = cache.account(&account_id).unwrap();
    assert!(portfolio.is_initialized());
    assert!(!account.calculated_account_state());
    assert_eq!(
        account.balance(Some(Currency::GBP())),
        Some(&AccountBalance::new(
            Money::from("1000.00 GBP"),
            Money::from("2.50 GBP"),
            Money::from("997.50 GBP"),
        )),
    );
}

#[rstest]
fn test_initialize_orders_cash_account_with_base_currency() {
    let instrument = InstrumentAny::CurrencyPair(default_fx_ccy(
        Symbol::from("AUD/USD"),
        Some(Venue::from("SIM")),
    ));

    let mut cache = Cache::new(None, None);
    cache.add_instrument(instrument.clone()).unwrap();

    let cache = Rc::new(RefCell::new(cache));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut portfolio = Portfolio::new(clock, Rc::clone(&cache), None);

    // Cash account with base_currency set (like Polymarket with USDC)
    let account_state = AccountState::new(
        AccountId::from("SIM-001"),
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::new(1000.0, Currency::USD()),
            Money::zero(Currency::USD()),
            Money::new(1000.0, Currency::USD()),
        )],
        vec![],
        true,
        UUID4::new(),
        0.into(),
        0.into(),
        Some(Currency::USD()),
    );
    portfolio.update_account(&account_state);
    cache
        .borrow_mut()
        .account_mut(&account_state.account_id)
        .unwrap()
        .set_calculate_account_state(true);

    // Create and accept an open order
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100"))
        .price(Price::new(0.50, 2))
        .build();

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, true)
        .unwrap();

    let submitted = submit_order(&order);
    order = cache
        .borrow_mut()
        .update_order(&OrderEventAny::Submitted(submitted))
        .unwrap();

    let accepted = accept_order(&order);
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(accepted))
        .unwrap();

    // This previously panicked with "RefCell already mutably borrowed"
    portfolio.initialize_orders();
}

#[rstest]
fn test_update_positions(mut portfolio: Portfolio, instrument_audusd: InstrumentAny) {
    let account_state = get_cash_account(None);
    portfolio.update_account(&account_state);

    // Create Order
    let mut order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.50"))
        .build();

    let order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("10.50"))
        .build();

    portfolio
        .cache()
        .borrow_mut()
        .add_order(order1.clone(), None, None, true)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order2.clone(), None, None, true)
        .unwrap();

    let order1_submitted = submit_order(&order1);
    order1
        .apply(OrderEventAny::Submitted(order1_submitted))
        .unwrap();
    portfolio.update_order(&OrderEventAny::Submitted(order1_submitted));

    // ACCEPTED
    let accepted1 = accept_order(&order1);
    order1.apply(OrderEventAny::Accepted(accepted1)).unwrap();
    portfolio.update_order(&OrderEventAny::Accepted(accepted1));

    let mut fill1 = fill_order(&order1);
    fill1.position_id = Some(PositionId::new("SSD"));

    let mut fill2 = fill_order(&order2);
    fill2.trade_id = TradeId::new("2");

    let mut position1 = Position::new(&instrument_audusd, fill1);
    position1.apply(&fill2);

    let order3 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("10.00"))
        .build();

    let mut fill3 = fill_order(&order3);
    fill3.position_id = Some(PositionId::new("SSsD"));

    let position2 = Position::new(&instrument_audusd, fill3);

    // Update the last quote
    let last = get_quote_tick(&instrument_audusd, 250_001.0, 250_002.0, 1.0, 1.0);

    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position1, OmsType::Hedging)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position2, OmsType::Hedging)
        .unwrap();
    portfolio.cache().borrow_mut().add_quote(last).unwrap();
    portfolio.update_quote_tick(&last);
    portfolio.initialize_positions();

    assert!(portfolio.is_net_long(&instrument_audusd.id()));
}

#[rstest]
fn test_opening_one_long_position_updates_portfolio(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_state = get_margin_account(None);
    portfolio.update_account(&account_state);

    // Create Order
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.00"))
        .build();

    let mut fill = fill_order(&order);
    fill.position_id = Some(PositionId::new("SSD"));

    // Update the last quote
    let last = get_quote_tick(&instrument_audusd, 10510.0, 10511.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(last).unwrap();
    portfolio.update_quote_tick(&last);

    let position = Position::new(&instrument_audusd, fill);

    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let position_opened = get_open_position(&position);
    portfolio.update_position(&PositionEvent::PositionOpened(position_opened));

    assert_eq!(
        portfolio
            .net_exposures(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(5896.11)
    );
    assert_eq!(
        portfolio
            .unrealized_pnls(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(-6445.89)
    );
    assert!(
        portfolio
            .realized_pnls(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .is_zero(),
    );
    assert_eq!(
        portfolio
            .net_exposure(&instrument_audusd.id(), None, None, None)
            .unwrap()
            .as_decimal(),
        dec!(5896.11)
    );
    assert_eq!(
        portfolio
            .unrealized_pnl(&instrument_audusd.id())
            .unwrap()
            .as_decimal(),
        dec!(-6445.89)
    );
    assert!(
        portfolio
            .realized_pnl(&instrument_audusd.id())
            .unwrap()
            .is_zero(),
    );
    assert_eq!(portfolio.net_position(&instrument_audusd.id()), dec!(0.561));
    assert!(portfolio.is_net_long(&instrument_audusd.id()));
    assert!(!portfolio.is_net_short(&instrument_audusd.id()));
    assert!(!portfolio.is_net_flat(&instrument_audusd.id()));
    assert!(!portfolio.is_completely_net_flat());
}

#[rstest]
fn test_opening_one_long_position_updates_portfolio_with_bar(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_state = get_margin_account(None);
    portfolio.update_account(&account_state);

    // Create Order
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.00"))
        .build();

    let mut fill = fill_order(&order);
    fill.position_id = Some(PositionId::new("SSD"));

    let position = Position::new(&instrument_audusd, fill);

    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let position_opened = get_open_position(&position);
    portfolio.update_position(&PositionEvent::PositionOpened(position_opened));

    let id = instrument_audusd.id();
    let index_type = BarType::from(format!("{id}-1-MINUTE-INDEX-EXTERNAL").as_str());

    let index = Bar {
        bar_type: index_type,
        ts_event: 2.into(),
        ts_init: 2.into(),
        ..get_bar(&instrument_audusd, 10000.0, 10000.0, 10000.0, 10000.0, 0.0)
    };

    msgbus::publish_bar(switchboard::get_bars_topic(index_type), &index);
    assert_eq!(portfolio.unrealized_pnl(&id), None);
    assert_eq!(portfolio.net_exposure(&id, None, None, None), None);

    let last = get_bar(&instrument_audusd, 10510.0, 10510.0, 10510.0, 10510.0, 0.0);
    msgbus::publish_bar(switchboard::get_bars_topic(last.bar_type), &last);
    msgbus::publish_bar(switchboard::get_bars_topic(index_type), &index);

    assert_eq!(
        portfolio
            .net_exposures(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(5896.11)
    );
    assert_eq!(
        portfolio
            .unrealized_pnls(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(-6445.89)
    );
    assert!(
        portfolio
            .realized_pnls(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .is_zero(),
    );
    assert_eq!(
        portfolio
            .net_exposure(&instrument_audusd.id(), None, None, None)
            .unwrap()
            .as_decimal(),
        dec!(5896.11)
    );
    assert_eq!(
        portfolio
            .unrealized_pnl(&instrument_audusd.id())
            .unwrap()
            .as_decimal(),
        dec!(-6445.89)
    );
    assert!(
        portfolio
            .realized_pnl(&instrument_audusd.id())
            .unwrap()
            .is_zero(),
    );
    assert_eq!(portfolio.net_position(&instrument_audusd.id()), dec!(0.561));
    assert!(portfolio.is_net_long(&instrument_audusd.id()));
    assert!(!portfolio.is_net_short(&instrument_audusd.id()));
    assert!(!portfolio.is_net_flat(&instrument_audusd.id()));
    assert!(!portfolio.is_completely_net_flat());
}

#[rstest]
fn test_opening_one_short_position_updates_portfolio(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_state = get_margin_account(None);
    portfolio.update_account(&account_state);

    // Create Order
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("2"))
        .build();

    let filled = build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        VenueOrderId::new("123456"),
        AccountId::new("SIM-001"),
        TradeId::new("1"),
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::new(10.0, 0),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("SSD")),
        Some(Money::from("12.2 USD")),
    );

    // Update the last quote
    let last = get_quote_tick(&instrument_audusd, 15510.15, 15510.25, 13.0, 4.0);

    portfolio.cache().borrow_mut().add_quote(last).unwrap();
    portfolio.update_quote_tick(&last);

    let position = Position::new(&instrument_audusd, filled);

    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let position_opened = get_open_position(&position);
    portfolio.update_position(&PositionEvent::PositionOpened(position_opened));

    assert_eq!(
        portfolio
            .net_exposures(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(31020.0)
    );
    assert_eq!(
        portfolio
            .unrealized_pnls(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(-31000.0)
    );
    assert_eq!(
        portfolio
            .realized_pnls(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(-12.2)
    );
    assert_eq!(
        portfolio
            .net_exposure(&instrument_audusd.id(), None, None, None)
            .unwrap()
            .as_decimal(),
        dec!(31020.0)
    );
    assert_eq!(
        portfolio
            .unrealized_pnl(&instrument_audusd.id())
            .unwrap()
            .as_decimal(),
        dec!(-31000.0)
    );
    assert_eq!(
        portfolio
            .realized_pnl(&instrument_audusd.id())
            .unwrap()
            .as_decimal(),
        dec!(-12.2)
    );
    assert_eq!(portfolio.net_position(&instrument_audusd.id()), dec!(-2));

    assert!(!portfolio.is_net_long(&instrument_audusd.id()));
    assert!(portfolio.is_net_short(&instrument_audusd.id()));
    assert!(!portfolio.is_net_flat(&instrument_audusd.id()));
    assert!(!portfolio.is_completely_net_flat());
}

#[rstest]
fn test_opening_positions_with_multi_asset_account(
    mut portfolio: Portfolio,
    instrument_btcusdt: InstrumentAny,
    instrument_ethusdt: InstrumentAny,
) {
    let account_state = get_margin_account(Some("BYBIT-01234"));
    portfolio.update_account(&account_state);

    let last_ethusd = get_quote_tick(&instrument_ethusdt, 376.05, 377.10, 16.0, 25.0);
    let last_btcusd = get_quote_tick(&instrument_btcusdt, 10500.05, 10501.51, 2.54, 0.91);

    portfolio
        .cache()
        .borrow_mut()
        .add_quote(last_ethusd)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_quote(last_btcusd)
        .unwrap();
    portfolio.update_quote_tick(&last_ethusd);
    portfolio.update_quote_tick(&last_btcusd);

    // Create Order
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_ethusdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10000"))
        .build();

    let account_id = AccountId::new("BYBIT-01234");

    let filled = build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        VenueOrderId::new("123456"),
        account_id,
        TradeId::new("1"),
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::new(376.0, 0),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("SSD")),
        Some(Money::from("12.2 USD")),
    );

    let position = Position::new(&instrument_ethusdt, filled);

    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let position_opened = get_open_position(&position);
    portfolio.update_position(&PositionEvent::PositionOpened(position_opened));

    assert_eq!(
        portfolio
            .net_exposures(&Venue::from("BYBIT"), None, None)
            .unwrap()
            .get(&Currency::ETH())
            .unwrap()
            .as_decimal(),
        dec!(26.59574468)
    );
    assert!(
        portfolio
            .unrealized_pnls(&Venue::from("BYBIT"), None, None)
            .unwrap()
            .get(&Currency::ETH())
            .unwrap()
            .is_zero()
    );
    assert_eq!(
        portfolio
            .net_exposure(&instrument_ethusdt.id(), None, None, None)
            .unwrap()
            .as_decimal(),
        dec!(26.59574468)
    );
}

#[rstest]
fn test_market_value_when_insufficient_data_for_xrate_returns_none(
    mut portfolio: Portfolio,
    instrument_btcusdt: InstrumentAny,
    instrument_ethusdt: InstrumentAny,
) {
    let account_state = get_margin_account(Some("BYBIT-01234"));
    portfolio.update_account(&account_state);

    // Create Order
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_ethusdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100"))
        .build();

    let filled = build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        VenueOrderId::new("123456"),
        AccountId::new("SIM-001"),
        TradeId::new("1"),
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::new(376.05, 0),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("SSD")),
        Some(Money::from("12.2 USD")),
    );

    let last_ethusd = get_quote_tick(&instrument_ethusdt, 376.05, 377.10, 16.0, 25.0);
    let last_btcusd = get_quote_tick(&instrument_btcusdt, 50000.00, 50000.00, 1.0, 1.0);

    let position = Position::new(&instrument_ethusdt, filled);
    let position_opened = get_open_position(&position);

    portfolio.update_position(&PositionEvent::PositionOpened(position_opened));
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));
    assert!(portfolio.recorded_realized_pnls().is_empty());

    portfolio
        .cache()
        .borrow_mut()
        .add_quote(last_ethusd)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_quote(last_btcusd)
        .unwrap();
    portfolio.update_quote_tick(&last_ethusd);
    portfolio.update_quote_tick(&last_btcusd);

    assert_eq!(
        portfolio
            .net_exposures(&Venue::from("BYBIT"), None, None)
            .unwrap()
            .get(&Currency::ETH())
            .unwrap()
            .as_decimal(),
        dec!(0.26595745)
    );
}

#[rstest]
fn test_opening_several_positions_updates_portfolio(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    instrument_gbpusd: InstrumentAny,
) {
    let account_state = get_margin_account(None);
    portfolio.update_account(&account_state);

    let last_audusd = get_quote_tick(&instrument_audusd, 0.80501, 0.80505, 1.0, 1.0);
    let last_gbpusd = get_quote_tick(&instrument_gbpusd, 1.30315, 1.30317, 1.0, 1.0);

    portfolio
        .cache()
        .borrow_mut()
        .add_quote(last_audusd)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_quote(last_gbpusd)
        .unwrap();
    portfolio.update_quote_tick(&last_audusd);
    portfolio.update_quote_tick(&last_gbpusd);

    // Create Order
    let order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100000"))
        .build();

    let order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_gbpusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100000"))
        .build();

    portfolio
        .cache()
        .borrow_mut()
        .add_order(order1.clone(), None, None, true)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order2.clone(), None, None, true)
        .unwrap();

    let fill1 = build_order_filled(
        order1.trader_id(),
        order1.strategy_id(),
        order1.instrument_id(),
        order1.client_order_id(),
        VenueOrderId::new("123456"),
        AccountId::new("SIM-001"),
        TradeId::new("1"),
        order1.order_side(),
        order1.order_type(),
        order1.quantity(),
        Price::new(376.05, 0),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("SSD")),
        Some(Money::from("12.2 USD")),
    );
    let fill2 = build_order_filled(
        order2.trader_id(),
        order2.strategy_id(),
        order2.instrument_id(),
        order2.client_order_id(),
        VenueOrderId::new("123456"),
        AccountId::new("SIM-001"),
        TradeId::new("1"),
        order2.order_side(),
        order2.order_type(),
        order2.quantity(),
        Price::new(376.05, 0),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("SSD")),
        Some(Money::from("12.2 USD")),
    );

    let position1 = Position::new(&instrument_audusd, fill1);
    let position2 = Position::new(&instrument_gbpusd, fill2);

    let position_opened1 = get_open_position(&position1);
    let position_opened2 = get_open_position(&position2);

    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position1, OmsType::Hedging)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position2, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(position_opened1));
    portfolio.update_position(&PositionEvent::PositionOpened(position_opened2));
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_state.account_id)
        .unwrap()
        .set_calculate_account_state(true);
    portfolio.initialize_positions();

    assert_eq!(
        portfolio
            .net_exposures(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(100000.00)
    );

    assert_eq!(
        portfolio
            .unrealized_pnls(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(-37500000.0)
    );

    assert_eq!(
        portfolio
            .realized_pnls(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(-12.2)
    );
    assert_eq!(
        portfolio.instrument_maintenance_margins(&Venue::test_default(), None),
        IndexMap::from([(instrument_gbpusd.id(), Money::from("1128000.00 USD"))])
    );
    assert_eq!(
        portfolio
            .net_exposure(&instrument_audusd.id(), None, None, None)
            .unwrap()
            .as_decimal(),
        dec!(100000.0)
    );
    assert_eq!(
        portfolio
            .net_exposure(&instrument_gbpusd.id(), None, None, None)
            .unwrap()
            .as_decimal(),
        dec!(100000.0)
    );
    assert!(
        portfolio
            .unrealized_pnl(&instrument_audusd.id())
            .unwrap()
            .is_zero(),
    );
    assert_eq!(
        portfolio
            .unrealized_pnl(&instrument_gbpusd.id())
            .unwrap()
            .as_decimal(),
        dec!(-37500000.0)
    );
    assert!(
        portfolio
            .realized_pnl(&instrument_audusd.id())
            .unwrap()
            .is_zero(),
    );
    assert_eq!(
        portfolio
            .realized_pnl(&instrument_gbpusd.id())
            .unwrap()
            .as_decimal(),
        dec!(-12.2)
    );
    assert_eq!(
        portfolio.net_position(&instrument_audusd.id()),
        Decimal::from_f64(100_000.0).unwrap()
    );
    assert_eq!(
        portfolio.net_position(&instrument_gbpusd.id()),
        Decimal::from_f64(100_000.0).unwrap()
    );
    assert!(portfolio.is_net_long(&instrument_audusd.id()));
    assert!(!portfolio.is_net_short(&instrument_audusd.id()));
    assert!(!portfolio.is_net_flat(&instrument_audusd.id()));
    assert!(!portfolio.is_completely_net_flat());
}

#[rstest]
fn test_modifying_position_updates_portfolio(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_state = get_margin_account(None);
    portfolio.update_account(&account_state);

    let last_audusd = get_quote_tick(&instrument_audusd, 0.80501, 0.80505, 1.0, 1.0);
    portfolio
        .cache()
        .borrow_mut()
        .add_quote(last_audusd)
        .unwrap();
    portfolio.update_quote_tick(&last_audusd);

    // Create Order
    let order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100000"))
        .build();

    let fill1 = build_order_filled(
        order1.trader_id(),
        order1.strategy_id(),
        order1.instrument_id(),
        order1.client_order_id(),
        VenueOrderId::new("123456"),
        AccountId::new("SIM-001"),
        TradeId::new("1"),
        order1.order_side(),
        order1.order_type(),
        order1.quantity(),
        Price::new(376.05, 0),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("SSD")),
        Some(Money::from("12.2 USD")),
    );

    let mut position1 = Position::new(&instrument_audusd, fill1);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position1, OmsType::Hedging)
        .unwrap();
    let position_opened1 = get_open_position(&position1);
    portfolio.update_position(&PositionEvent::PositionOpened(position_opened1));

    let order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("50000"))
        .build();

    let fill2 = build_order_filled(
        order2.trader_id(),
        order2.strategy_id(),
        order2.instrument_id(),
        order2.client_order_id(),
        VenueOrderId::new("123456"),
        AccountId::new("SIM-001"),
        TradeId::new("2"),
        order2.order_side(),
        order2.order_type(),
        order2.quantity(),
        Price::new(1.00, 0),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("SSD")),
        Some(Money::from("1.2 USD")),
    );

    position1.apply(&fill2);
    let position1_changed = get_changed_position(&position1);

    portfolio.update_position(&PositionEvent::PositionChanged(position1_changed));
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_state.account_id)
        .unwrap()
        .set_calculate_account_state(true);
    portfolio.initialize_positions();

    assert_eq!(
        portfolio
            .net_exposures(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(100000.0)
    );

    assert_eq!(
        portfolio
            .unrealized_pnls(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(-37500000.0)
    );

    assert_eq!(
        portfolio
            .realized_pnls(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(-12.2)
    );
    assert_eq!(
        portfolio.instrument_maintenance_margins(&Venue::test_default(), None),
        IndexMap::from([(instrument_audusd.id(), Money::from("1128000.00 USD"))])
    );
    assert_eq!(
        portfolio
            .net_exposure(&instrument_audusd.id(), None, None, None)
            .unwrap()
            .as_decimal(),
        dec!(100000.0)
    );
    assert_eq!(
        portfolio
            .unrealized_pnl(&instrument_audusd.id())
            .unwrap()
            .as_decimal(),
        dec!(-37500000.0)
    );
    assert_eq!(
        portfolio
            .realized_pnl(&instrument_audusd.id())
            .unwrap()
            .as_decimal(),
        dec!(-12.2)
    );
    assert_eq!(
        portfolio.net_position(&instrument_audusd.id()),
        Decimal::from_f64(100_000.0).unwrap()
    );
    assert!(portfolio.is_net_long(&instrument_audusd.id()));
    assert!(!portfolio.is_net_short(&instrument_audusd.id()));
    assert!(!portfolio.is_net_flat(&instrument_audusd.id()));
    assert!(!portfolio.is_completely_net_flat());
    assert_eq!(
        portfolio.unrealized_pnls(&Venue::from("BINANCE"), None, None),
        Some(IndexMap::new())
    );
    assert_eq!(
        portfolio.realized_pnls(&Venue::from("BINANCE"), None, None),
        Some(IndexMap::new())
    );
    assert_eq!(
        portfolio.net_exposures(&Venue::from("BINANCE"), None, None),
        None
    );
}

#[rstest]
fn test_closing_position_updates_portfolio(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    // Create margin account with 1,000,000 USD balance
    let account_id = AccountId::new("SIM-01234");
    let account_state = AccountState::new(
        account_id,
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::new(1_000_000.0, Currency::USD()),
            Money::zero(Currency::USD()),
            Money::new(1_000_000.0, Currency::USD()),
        )],
        vec![],
        true,
        uuid4(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::USD()),
    );

    portfolio.update_account(&account_state);

    // Create first order (BUY 100,000 AUD/USD)
    let order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100000"))
        .build();

    let fill1 = build_order_filled(
        order1.trader_id(),
        StrategyId::new("S-1"),
        order1.instrument_id(),
        order1.client_order_id(),
        VenueOrderId::new("123456"),
        account_id,
        TradeId::new("1"),
        order1.order_side(),
        order1.order_type(),
        order1.quantity(),
        Price::new(1.00000, 5), // Fill at 1.00000
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("P-123456")),
        Some(Money::new(2.0, Currency::USD())), // Commission for opening trade
    );

    // Create position from first fill
    let mut position = Position::new(&instrument_audusd, fill1);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    // Add quote tick for market data (needed for PnL calculations)
    let quote_tick = get_quote_tick(&instrument_audusd, 1.00000, 1.00001, 1.0, 1.0);
    portfolio
        .cache()
        .borrow_mut()
        .add_quote(quote_tick)
        .unwrap();
    portfolio.update_quote_tick(&quote_tick);

    let position_opened = get_open_position(&position);
    portfolio.update_position(&PositionEvent::PositionOpened(position_opened));

    // Create second order (SELL 100,000 AUD/USD to close position)
    let order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("100000"))
        .build();

    let fill2 = build_order_filled(
        order2.trader_id(),
        StrategyId::new("S-1"),
        order2.instrument_id(),
        order2.client_order_id(),
        VenueOrderId::new("789012"),
        account_id,
        TradeId::new("2"),
        order2.order_side(),
        order2.order_type(),
        order2.quantity(),
        Price::new(1.00010, 5), // Fill at 1.00010 (10 pip profit)
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("P-123456")),
        Some(Money::new(2.0, Currency::USD())), // Commission for closing trade
    );

    // Apply the closing fill to the position
    position.apply(&fill2);
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position)
        .unwrap();

    // Update quote tick for closing price (needed for PnL calculations)
    let closing_quote_tick = get_quote_tick(&instrument_audusd, 1.00010, 1.00011, 1.0, 1.0);
    portfolio
        .cache()
        .borrow_mut()
        .add_quote(closing_quote_tick)
        .unwrap();
    portfolio.update_quote_tick(&closing_quote_tick);

    // Update portfolio with position closed event
    let position_closed = get_close_position(&position);
    portfolio.update_position(&PositionEvent::PositionClosed(position_closed));

    // Check portfolio state after position closure
    assert_eq!(
        portfolio.net_exposures(&Venue::test_default(), None, None),
        Some(IndexMap::new())
    );
    assert_eq!(
        portfolio.unrealized_pnls(&Venue::test_default(), None, None),
        Some(IndexMap::new())
    );

    let realized_pnls = portfolio
        .realized_pnls(&Venue::test_default(), None, None)
        .unwrap();
    assert_eq!(
        realized_pnls.get(&Currency::USD()).unwrap().as_decimal(),
        dec!(6.0) // Expected realized PnL: 10 USD profit - 4 USD commission = 6 USD
    );

    // Check instrument-specific values
    // Calculate total PnL manually (realized + unrealized)
    let realized_pnl_instrument = portfolio.realized_pnl(&instrument_audusd.id());
    let unrealized_pnl_instrument = portfolio.unrealized_pnl(&instrument_audusd.id());
    assert_eq!(realized_pnl_instrument, Some(Money::from("6.00 USD")));
    assert_eq!(
        unrealized_pnl_instrument,
        Some(Money::zero(Currency::USD()))
    );

    assert_eq!(
        portfolio.instrument_maintenance_margins(&Venue::test_default(), None),
        IndexMap::new()
    ); // No maintenance margins

    let net_exposure = portfolio.net_exposure(&instrument_audusd.id(), None, None, None);
    assert_eq!(net_exposure, Some(Money::zero(Currency::USD())));

    let unrealized_pnl = portfolio.unrealized_pnl(&instrument_audusd.id());
    assert_eq!(unrealized_pnl, Some(Money::zero(Currency::USD())));

    let realized_pnl = portfolio.realized_pnl(&instrument_audusd.id());
    assert_eq!(realized_pnl, Some(Money::from("6.00 USD")));

    // Calculate total PnLs manually (realized + unrealized for venue)
    let realized_pnls_venue_final = portfolio
        .realized_pnls(&Venue::test_default(), None, None)
        .unwrap();
    assert_eq!(
        realized_pnls_venue_final
            .get(&Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(6.0)
    );

    // Check position state
    assert_eq!(
        portfolio.net_position(&instrument_audusd.id()),
        Decimal::ZERO
    ); // Zero net position
    assert!(!portfolio.is_net_long(&instrument_audusd.id())); // Not long
    assert!(!portfolio.is_net_short(&instrument_audusd.id())); // Not short
    assert!(portfolio.is_net_flat(&instrument_audusd.id())); // Flat position
    assert!(portfolio.is_completely_net_flat()); // Portfolio is completely flat
}

#[rstest]
fn test_position_records_account_currency_realized_pnl(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    simple_cache.set_mark_xrate(Currency::USD(), Currency::EUR(), 0.9);

    let config = PortfolioConfig::builder()
        .use_mark_xrates(true)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );

    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::new(1_000.0, Currency::EUR()),
            Money::zero(Currency::EUR()),
            Money::new(1_000.0, Currency::EUR()),
        )],
        vec![],
        true,
        uuid4(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::EUR()),
    ));

    let position_id = PositionId::new("P-ACCOUNT-PNL");
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 2),
        position_id,
    );
    let position = Position::new(&instrument_audusd, fill);

    let closed_position = Position {
        side: PositionSide::Flat,
        signed_qty: 0.into(),
        quantity: Quantity::from("0"),
        ts_last: UnixNanos::from(1),
        ts_closed: Some(UnixNanos::from(1)),
        realized_pnl: Some(Money::from("12.34 USD")),
        ..position.clone()
    };

    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&closed_position)
        .unwrap();
    let position_closed = PositionEvent::PositionClosed(get_closed_position(&closed_position));
    portfolio.update_position(&position_closed);
    portfolio.update_position(&position_closed);

    let recorded = portfolio.recorded_realized_pnls();
    assert_eq!(recorded.get(&Currency::USD()).unwrap().len(), 1);
    assert_eq!(recorded.get(&Currency::EUR()).unwrap().len(), 1);

    let usd_record = recorded
        .get(&Currency::USD())
        .and_then(|pnls| pnls.first())
        .unwrap();
    assert_eq!(*usd_record, (position_id, UnixNanos::from(1), 12.34));

    let eur_record = recorded
        .get(&Currency::EUR())
        .and_then(|pnls| pnls.first())
        .unwrap();
    assert_eq!(*eur_record, (position_id, UnixNanos::from(1), 11.11));

    // A NETTING reopen reuses the position ID under a new `ts_opened`, so this is a
    // distinct cycle whose close must record again rather than dedup against the first.
    let reopened_closed_position = Position {
        side: PositionSide::Flat,
        signed_qty: 0.into(),
        quantity: Quantity::from("0"),
        ts_opened: UnixNanos::from(2),
        ts_last: UnixNanos::from(3),
        ts_closed: Some(UnixNanos::from(3)),
        realized_pnl: Some(Money::from("20.00 USD")),
        ..position
    };

    portfolio
        .cache()
        .borrow_mut()
        .update_position(&reopened_closed_position)
        .unwrap();
    let reopened_closed =
        PositionEvent::PositionClosed(get_closed_position(&reopened_closed_position));
    portfolio.update_position(&reopened_closed);
    portfolio.update_position(&reopened_closed);

    let recorded = portfolio.recorded_realized_pnls();
    assert_eq!(
        recorded.get(&Currency::USD()).unwrap(),
        &vec![
            (position_id, UnixNanos::from(1), 12.34),
            (position_id, UnixNanos::from(3), 20.00),
        ],
    );
    assert_eq!(
        recorded.get(&Currency::EUR()).unwrap(),
        &vec![
            (position_id, UnixNanos::from(1), 11.11),
            (position_id, UnixNanos::from(3), 18.00),
        ],
    );
}

#[rstest]
#[case::different_pnls("0.90", -10.0, 0.5, [true, true])]
#[case::equal_pnls("1.10", 10.0, 1.0, [true, true])]
#[case::first_close_unrecorded("0.90", -10.0, 0.5, [false, true])]
#[case::second_equal_close_unrecorded("1.10", 10.0, 1.0, [true, false])]
fn test_netting_cycles_with_same_timestamps_record_each_pnl_once(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    #[case] second_close_px: &str,
    #[case] second_pnl: f64,
    #[case] win_rate: f64,
    #[case] record_close: [bool; 2],
) {
    let account_id = AccountId::new("SIM-001");
    let position_id = PositionId::new("P-SAME-TIMESTAMPS");
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));
    let mut position = None;

    for (cycle, close_px) in ["1.10", second_close_px].iter().enumerate() {
        let mut opening_fill = make_fill_for_account(
            &instrument_audusd,
            account_id,
            OrderSide::Buy,
            Quantity::from("100"),
            Price::from("1.00"),
            position_id,
        );
        opening_fill.event_id = UUID4::new();
        opening_fill.trade_id = TradeId::new(format!("OPEN-{cycle}"));
        opening_fill.ts_event = UnixNanos::from(11);
        let current =
            position.get_or_insert_with(|| Position::new(&instrument_audusd, opening_fill.clone()));
        if cycle > 0 {
            current.apply(&opening_fill);
            portfolio
                .cache()
                .borrow_mut()
                .update_position(current)
                .unwrap();
        } else {
            portfolio
                .cache()
                .borrow_mut()
                .add_position(current, OmsType::Netting)
                .unwrap();
        }

        portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(current)));

        let mut closing_fill = make_fill_for_account(
            &instrument_audusd,
            account_id,
            OrderSide::Sell,
            Quantity::from("100"),
            Price::from(*close_px),
            position_id,
        );
        closing_fill.event_id = UUID4::new();
        closing_fill.trade_id = TradeId::new(format!("CLOSE-{cycle}"));
        closing_fill.ts_event = UnixNanos::from(13);
        current.apply(&closing_fill);
        assert_eq!(current.ts_opened, UnixNanos::from(11));
        assert_eq!(current.ts_closed, Some(UnixNanos::from(13)));
        portfolio
            .cache()
            .borrow_mut()
            .update_position(current)
            .unwrap();

        if record_close[cycle] {
            let closed = PositionEvent::PositionClosed(get_closed_position(current));
            portfolio.update_position(&closed);
            portfolio.update_position(&closed);
            portfolio.update_position(&PositionEvent::PositionClosed(get_closed_position(current)));
        }

        if cycle == 0 {
            portfolio
                .cache()
                .borrow_mut()
                .snapshot_position(current)
                .unwrap();
        }
    }

    let recorded = portfolio.recorded_realized_pnls();
    let analyzer = portfolio.analyzer();
    let stats = analyzer
        .get_performance_stats_pnls(Some(&Currency::USD()), None)
        .unwrap();
    let ts = UnixNanos::from(13);
    let snapshot_id = portfolio
        .cache()
        .borrow()
        .position_snapshots(Some(&position_id), None)[0]
        .id;

    let first_id = if record_close[0] {
        position_id
    } else {
        snapshot_id
    };

    let first = (first_id, ts, 10.0);
    let second = (position_id, ts, second_pnl);
    let expected_recorded: Vec<_> = [first, second]
        .into_iter()
        .zip(record_close)
        .filter_map(|(row, recorded)| recorded.then_some(row))
        .collect();

    let expected = if record_close[1] {
        vec![first, second]
    } else {
        vec![second, first]
    };

    assert_eq!(stats["Win Rate"], win_rate);
    assert_eq!(recorded[&Currency::USD()], expected_recorded);
    assert_eq!(
        analyzer.realized_pnls(Some(&Currency::USD())),
        Some(expected)
    );
}

#[rstest]
#[case::current_cycle(false)]
#[case::archived_cycle(true)]
fn test_fill_void_removes_reopened_cycles_from_trade_pnl(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
    #[case] void_archived_cycle: bool,
) {
    let usd = Currency::USD();
    let eur = Currency::EUR();
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    simple_cache.set_mark_xrate(usd, eur, 0.9);
    let config = PortfolioConfig::builder()
        .use_mark_xrates(true)
        .build()
        .unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );

    let account_id = AccountId::new("SIM-001");
    let balance = Money::from("1000 EUR");
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Margin,
        vec![AccountBalance::new(balance, Money::zero(eur), balance)],
        vec![],
        true,
        uuid4(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(eur),
    ));

    let position_id = PositionId::new("P-REOPENED-CYCLE");

    let fills: Vec<_> = [
        (OrderSide::Buy, "1.00"),
        (OrderSide::Sell, "0.98"),
        (OrderSide::Buy, "1.00"),
        (OrderSide::Sell, "0.97"),
        (OrderSide::Buy, "1.00"),
        (OrderSide::Sell, "1.01"),
        (OrderSide::Sell, "1.04"),
        (OrderSide::Buy, "1.00"),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (side, price))| {
        let mut fill = make_fill_for_account(
            &instrument_audusd,
            account_id,
            side,
            Quantity::from("100"),
            Price::from(price),
            position_id,
        );
        fill.client_order_id = ClientOrderId::new(format!("O-{index}"));
        fill.trade_id = TradeId::new(format!("T-{index}"));
        fill.event_id = UUID4::new();
        fill.ts_event = UnixNanos::from(index as u64 + 1);
        fill
    })
    .collect();

    let mut position = Position::new(&instrument_audusd, fills[0].clone());
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    for fill in &fills[1..] {
        if position.is_closed() {
            portfolio
                .cache()
                .borrow_mut()
                .snapshot_position(&position)
                .unwrap();
        }

        position.apply(fill);
        if position.is_closed() {
            portfolio
                .cache()
                .borrow_mut()
                .update_position(&position)
                .unwrap();
            portfolio.update_position(&PositionEvent::PositionClosed(get_closed_position(
                &position,
            )));
        }
    }

    let record = |ts: u64, pnl| (position_id, UnixNanos::from(ts), pnl);
    let before_usd = vec![
        record(2, -2.0),
        record(4, -3.0),
        record(6, 1.0),
        record(8, 4.0),
    ];
    let before_eur = vec![
        record(2, -1.8),
        record(4, -2.7),
        record(6, 0.9),
        record(8, 3.6),
    ];
    let before = portfolio.analyzer();
    assert_eq!(
        before.trade_pnl_records(Some(&usd)),
        Some(before_usd.clone())
    );
    assert_eq!(before.trade_pnl_records(Some(&eur)), Some(before_eur));
    assert_eq!(
        before.get_performance_stats_pnls(Some(&eur), None).unwrap()["Max Winner"],
        3.6
    );

    portfolio.cache().borrow_mut().set_mark_xrate(usd, eur, 0.5);

    if void_archived_cycle {
        let (correction, closed_pnl) = apply_position_fill_void(&mut position, &fills[5], None);
        let mut cache = portfolio.cache().borrow_mut();
        cache.update_position(&position).unwrap();
        cache.settle_position_snapshots(&position, closed_pnl);
        let balance_snapshots = cache.position_snapshots(Some(&position_id), None);
        assert_eq!(balance_snapshots.len(), 1);
        assert_eq!(
            balance_snapshots[0].realized_pnl,
            Some(Money::from("-1 USD"))
        );
        drop(cache);
        portfolio.update_order(&OrderEventAny::FillVoided(correction));
    } else {
        portfolio
            .cache()
            .borrow_mut()
            .snapshot_position(&position)
            .unwrap();
        assert_eq!(
            portfolio.analyzer().trade_pnl_records(Some(&usd)),
            Some(before_usd)
        );
        void_position_fill(&mut portfolio, &mut position, &fills[7]);
    }

    let after = portfolio.analyzer();
    let recorded = portfolio.recorded_realized_pnls();
    let mut expected_usd = vec![record(2, -2.0), record(4, -3.0)];
    let mut expected_eur = vec![record(2, -1.8), record(4, -2.7)];

    if void_archived_cycle {
        expected_usd.push(record(7, 4.0));
        expected_eur.push(record(7, 2.0));
    } else {
        expected_usd.push(record(6, 1.0));
        expected_eur.push(record(6, 0.9));
    }

    assert!(position.is_open());
    assert_eq!(recorded[&usd], expected_usd);
    assert_eq!(recorded[&eur], expected_eur);
    assert_eq!(after.trade_pnl_records(Some(&eur)), Some(expected_eur));
    let stats = after.get_performance_stats_pnls(Some(&eur), None).unwrap();

    if void_archived_cycle {
        expected_usd.push(record(8, 0.0));
        assert_eq!(stats["Max Winner"], 2.0);
    } else {
        expected_usd.push(record(7, 0.0));
        assert_eq!(stats["Max Winner"], 0.9);
    }

    assert_eq!(after.trade_pnl_records(Some(&usd)), Some(expected_usd));
}

#[rstest]
fn test_closed_position_fill_void_keeps_recorded_cycle_identity(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    let position_id = PositionId::new("P-CORRECTED-CYCLE");
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));
    let mut fills = Vec::new();

    for (index, (side, price, timestamp)) in [
        (OrderSide::Buy, "1.00", 11),
        (OrderSide::Buy, "1.00", 11),
        (OrderSide::Sell, "1.00", 12),
        (OrderSide::Sell, "1.10", 13),
    ]
    .into_iter()
    .enumerate()
    {
        let mut fill = make_fill_for_account(
            &instrument_audusd,
            account_id,
            side,
            Quantity::from("100"),
            Price::from(price),
            position_id,
        );
        fill.client_order_id = ClientOrderId::new(format!("O-{index}"));
        fill.trade_id = TradeId::new(format!("T-{index}"));
        fill.event_id = UUID4::new();
        fill.ts_event = UnixNanos::from(timestamp);
        fills.push(fill);
    }

    let mut position = Position::new(&instrument_audusd, fills[0].clone());
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    for fill in &fills[1..] {
        position.apply(fill);
    }

    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionClosed(get_closed_position(
        &position,
    )));
    let expected = vec![(position_id, UnixNanos::from(13), 10.0)];
    assert_eq!(
        portfolio.recorded_realized_pnls()[&Currency::USD()],
        expected
    );

    for index in [2, 0] {
        void_position_fill(&mut portfolio, &mut position, &fills[index]);
    }

    let analyzer = portfolio.analyzer();
    assert_eq!(
        position
            .events
            .iter()
            .map(|fill| fill.event_id)
            .collect::<Vec<_>>(),
        vec![fills[1].event_id, fills[3].event_id]
    );
    assert_eq!(position.ts_opened, UnixNanos::from(11));
    assert_eq!(position.ts_closed, Some(UnixNanos::from(13)));
    assert_eq!(position.realized_pnl, Some(Money::from("10.00 USD")));
    assert_eq!(
        portfolio.recorded_realized_pnls()[&Currency::USD()],
        expected
    );
    assert_eq!(
        analyzer.realized_pnls(Some(&Currency::USD())),
        Some(expected)
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FeeSnapshot {
    Identified,
    Legacy,
    LegacyRollback,
    LegacyInheritedOrder,
    LegacyCollision,
    LegacyOtherAccount,
    Adjustment,
}

#[rstest]
#[case::separate_replay(false, false, FeeSnapshot::Identified)]
#[case::retained_replay(true, false, FeeSnapshot::Identified)]
#[case::same_order_and_timestamp(false, true, FeeSnapshot::Identified)]
#[case::legacy_snapshot(true, false, FeeSnapshot::Legacy)]
#[case::legacy_rollback(true, false, FeeSnapshot::LegacyRollback)]
#[case::legacy_inherited_order(true, false, FeeSnapshot::LegacyInheritedOrder)]
#[case::legacy_collision(false, true, FeeSnapshot::LegacyCollision)]
#[case::legacy_other_account(false, true, FeeSnapshot::LegacyOtherAccount)]
#[case::funding_adjustment(false, true, FeeSnapshot::Adjustment)]
fn test_closed_position_records_retained_commission_without_fills(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    #[case] retain_replay: bool,
    #[case] same_order: bool,
    #[case] snapshot_kind: FeeSnapshot,
) {
    let account_id = AccountId::new("SIM-001");
    let position_id = PositionId::new("P-VOIDED-COMMISSION");
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));
    let mut fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("100"),
        Price::from("1.00"),
        position_id,
    );
    fill.event_id = UUID4::new();
    fill.commission = Some(Money::from("1.23 USD"));
    fill.ts_event = UnixNanos::from(7);
    let mut position = Position::new(&instrument_audusd, fill.clone());
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    void_position_fill(&mut portfolio, &mut position, &fill);
    for _ in 0..2 {
        portfolio.update_position(&PositionEvent::PositionClosed(get_closed_position(
            &position,
        )));
    }

    let expected = vec![(position_id, UnixNanos::from(7), -1.23)];
    assert!(position.events.is_empty());
    assert!(position.is_closed());
    assert_eq!(position.realized_pnl, Some(Money::from("-1.23 USD")));
    assert_eq!(
        portfolio.recorded_realized_pnls()[&Currency::USD()],
        expected
    );
    assert_eq!(
        portfolio.analyzer().realized_pnls(Some(&Currency::USD())),
        Some(expected)
    );

    let mut snapshot = position.clone_for_snapshot();
    if snapshot_kind != FeeSnapshot::Identified {
        snapshot.fee_only_fill_id = None;
        portfolio.reset();
    }

    if snapshot_kind == FeeSnapshot::Adjustment {
        let mut adjusted = Position::new(&instrument_audusd, fill.clone());
        apply_position_funding(&mut adjusted, Money::from("-1.23 USD"), fill.ts_event);
        apply_position_fill_void(&mut adjusted, &fill, fill.commission);
        assert_eq!(adjusted.realized_pnl, snapshot.realized_pnl);
        assert!(adjusted.commissions.is_empty());
        snapshot = adjusted.clone_for_snapshot();
    }

    if snapshot_kind == FeeSnapshot::LegacyInheritedOrder {
        snapshot.opening_order_id = ClientOrderId::new("O-VOIDED-OPENING-ORDER");
    }

    portfolio
        .cache()
        .borrow_mut()
        .snapshot_position(&snapshot)
        .unwrap();

    if !same_order {
        fill.client_order_id = ClientOrderId::new("O-SECOND-CYCLE");
    }

    if snapshot_kind == FeeSnapshot::LegacyOtherAccount {
        fill.account_id = AccountId::new("SIM-002");
        portfolio.update_account(&get_margin_account(Some(fill.account_id.as_str())));
    }

    fill.trade_id = TradeId::new("T-SECOND-CYCLE");
    fill.event_id = UUID4::new();
    if !matches!(
        snapshot_kind,
        FeeSnapshot::LegacyCollision | FeeSnapshot::LegacyOtherAccount | FeeSnapshot::Adjustment
    ) {
        fill.commission = Some(Money::from("2 USD"));
    }

    let commission_voided = if snapshot_kind == FeeSnapshot::LegacyRollback {
        fill.commission
    } else {
        None
    };

    if retain_replay {
        position.apply(&fill);
        if commission_voided.is_none() {
            fill.last_qty = Quantity::from("50");
        }
    } else {
        position = Position::new(&instrument_audusd, fill.clone());
    }

    if snapshot_kind == FeeSnapshot::LegacyCollision {
        let mut next_fill = fill.clone();
        next_fill.client_order_id = ClientOrderId::new("O-THIRD-CYCLE");
        next_fill.trade_id = TradeId::new("T-THIRD-CYCLE");
        next_fill.event_id = UUID4::new();
        next_fill.commission = None;
        position.apply(&next_fill);
    }

    portfolio
        .cache()
        .borrow_mut()
        .replace_position(&position, OmsType::Netting, false, false)
        .unwrap();
    void_position_fill_with_commission(&mut portfolio, &mut position, &fill, commission_voided);

    let first = (position_id, UnixNanos::from(7), -1.23);
    let second = (position_id, UnixNanos::from(7), -2.0);

    let (recorded, expected) = if snapshot_kind == FeeSnapshot::LegacyCollision {
        (vec![first], vec![(position_id, first.1, 0.0), first])
    } else if snapshot_kind == FeeSnapshot::LegacyRollback {
        (vec![first], vec![first])
    } else if matches!(
        snapshot_kind,
        FeeSnapshot::LegacyOtherAccount | FeeSnapshot::Adjustment
    ) {
        let snapshot_id = portfolio
            .cache()
            .borrow()
            .position_snapshots(Some(&position_id), None)[0]
            .id;
        (vec![first], vec![(snapshot_id, first.1, first.2), first])
    } else if retain_replay {
        (vec![first], vec![second, first])
    } else {
        (vec![first, second], vec![first, second])
    };

    assert_eq!(
        portfolio
            .recorded_realized_pnls()
            .remove(&Currency::USD())
            .unwrap_or_default(),
        recorded
    );
    assert_eq!(
        portfolio.analyzer().realized_pnls(Some(&Currency::USD())),
        Some(expected)
    );

    if snapshot_kind == FeeSnapshot::LegacyRollback {
        let mut restored = position.clone();
        restored.fee_only_fill_id = None;
        portfolio
            .cache()
            .borrow_mut()
            .update_position(&restored)
            .unwrap();
        portfolio.reset();
        assert_eq!(
            portfolio.analyzer().realized_pnls(Some(&Currency::USD())),
            Some(vec![first])
        );

        portfolio
            .cache()
            .borrow_mut()
            .snapshot_position(&position)
            .unwrap();
        portfolio.reset();
        assert_eq!(
            portfolio.analyzer().realized_pnls(Some(&Currency::USD())),
            Some(vec![first])
        );

        let mut next = fill;
        next.client_order_id = ClientOrderId::new("O-REOPENED-AGAIN");
        next.trade_id = TradeId::new("T-REOPENED-AGAIN");
        next.event_id = UUID4::new();
        next.ts_event = UnixNanos::from(8);
        next.commission = None;
        let reopened = Position::new(&instrument_audusd, next);
        // The cache archives a cycle once, but an existing archive can hold it twice
        let repeated = Cache::default()
            .snapshot_position_encoded(&position)
            .unwrap();
        let mut cache = portfolio.cache().borrow_mut();
        cache
            .restore_snapshot_blob(
                &format!("{}{position_id}/2", CacheSnapshotRef::POSITION_PREFIX),
                repeated.blob,
            )
            .unwrap();
        cache
            .replace_position(&reopened, OmsType::Netting, false, true)
            .unwrap();
        let snapshots = cache.position_snapshots(Some(&position_id), None);
        drop(cache);

        assert_eq!(snapshots.len(), 3);
        assert_eq!(
            portfolio.analyzer().realized_pnls(Some(&Currency::USD())),
            Some(vec![
                (snapshots[1].id, first.1, first.2),
                (position_id, 8.into(), 0.0)
            ])
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoricalClose {
    Filled,
    Fee,
    Funding,
}

#[rstest]
#[case::filled(HistoricalClose::Filled)]
#[case::retained_fee(HistoricalClose::Fee)]
#[case::funding(HistoricalClose::Funding)]
fn test_replayed_trade_pnl_keeps_historical_account_and_chronology(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
    #[case] close_kind: HistoricalClose,
    #[values(false, true)] rollback: bool,
) {
    let usd = Currency::USD();
    let eur = Currency::EUR();
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    simple_cache.set_mark_xrate(usd, eur, 0.5);

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(
            PortfolioConfig::builder()
                .use_mark_xrates(true)
                .build()
                .unwrap(),
        ),
    );

    let account_a = AccountId::new("SIM-001");
    let account_b = AccountId::new("SIM-002");
    for (account_id, currency) in [(account_a, usd), (account_b, eur)] {
        let balance = Money::new(1000.0, currency);
        portfolio.update_account(&AccountState::new(
            account_id,
            AccountType::Margin,
            vec![AccountBalance::new(balance, Money::zero(currency), balance)],
            vec![],
            true,
            UUID4::new(),
            0.into(),
            0.into(),
            Some(currency),
        ));
    }

    let position_id = PositionId::new("P-REPLAYED-ACCOUNT");
    let recent_id = PositionId::new("P-RECENT-ACCOUNT");

    let make_fill = |account_id, position_id, ts: u64, side, price| {
        let mut fill = make_fill_for_account(
            &instrument_audusd,
            account_id,
            side,
            Quantity::from("100"),
            Price::from(price),
            position_id,
        );
        fill.client_order_id = ClientOrderId::new(format!("O-{ts}"));
        fill.trade_id = TradeId::new(format!("T-{ts}"));
        fill.event_id = UUID4::new();
        fill.ts_event = ts.into();
        fill
    };

    let mut opening = make_fill(account_a, position_id, 7, OrderSide::Buy, "1.00");
    if close_kind == HistoricalClose::Fee {
        opening.commission = Some(Money::from("1.23 USD"));
    }

    let mut archived = Position::new(&instrument_audusd, opening.clone());

    let historical = match close_kind {
        HistoricalClose::Filled => {
            archived.apply(&make_fill(
                account_a,
                position_id,
                8,
                OrderSide::Sell,
                "1.03",
            ));
            (position_id, 8.into(), 3.0)
        }
        HistoricalClose::Fee => {
            apply_position_fill_void(&mut archived, &opening, None);
            (position_id, 7.into(), -1.23)
        }
        HistoricalClose::Funding => {
            apply_position_funding(&mut archived, Money::from("-1.23 USD"), opening.ts_event);
            apply_position_fill_void(&mut archived, &opening, None);
            (position_id, 7.into(), -1.23)
        }
    };

    let mut legacy = archived.clone_for_snapshot();
    legacy.fee_only_fill_id = None;

    let mut recent = Position::new(
        &instrument_audusd,
        make_fill(account_b, recent_id, 20, OrderSide::Buy, "1.00"),
    );

    recent.apply(&make_fill(
        account_b,
        recent_id,
        21,
        OrderSide::Sell,
        "1.04",
    ));
    portfolio
        .cache()
        .borrow_mut()
        .add_position_without_order(&recent, OmsType::Netting)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionClosed(get_closed_position(&recent)));

    let mut next = make_fill(account_b, position_id, 22, OrderSide::Buy, "1.00");
    let mut reopened = Position::new(&instrument_audusd, next.clone());
    reopened.transfer_replay_state_from(&mut archived);
    portfolio
        .cache()
        .borrow_mut()
        .add_position_without_order(&reopened, OmsType::Netting)
        .unwrap();

    if !rollback {
        next.last_qty = Quantity::from("50");
    }

    void_position_fill(&mut portfolio, &mut reopened, &next);

    let recorded = portfolio.recorded_realized_pnls();
    assert_eq!(recorded[&eur], vec![(recent_id, 21.into(), 2.0)]);
    assert_eq!(
        recorded[&usd],
        vec![historical, (recent_id, 21.into(), 4.0)]
    );

    if close_kind == HistoricalClose::Fee && rollback {
        let next = make_fill(account_b, position_id, 23, OrderSide::Buy, "1.00");
        let next = Position::new(&instrument_audusd, next);
        let mut cache = portfolio.cache().borrow_mut();
        cache.snapshot_position(&legacy).unwrap();
        cache.snapshot_position(&reopened).unwrap();
        cache
            .replace_position(&next, OmsType::Netting, false, true)
            .unwrap();
        let snapshots = cache.position_snapshots(Some(&position_id), None);
        drop(cache);
        portfolio.reset();

        assert_eq!(snapshots[0].account_id, account_a);
        assert_eq!(snapshots[1].account_id, account_b);
        assert_eq!(
            portfolio.analyzer().realized_pnls(Some(&usd)),
            Some(vec![
                (snapshots[1].id, historical.1, historical.2),
                (recent_id, 21.into(), 4.0),
                (position_id, 23.into(), 0.0),
            ])
        );
    }
}

fn apply_position_funding(position: &mut Position, pnl: Money, ts: UnixNanos) {
    position
        .apply_adjustment(PositionAdjusted::new(
            position.trader_id,
            position.strategy_id,
            position.instrument_id,
            position.id,
            position.account_id,
            PositionAdjustmentType::Funding,
            None,
            Some(pnl),
            None,
            UUID4::new(),
            ts,
            ts,
        ))
        .unwrap();
}

#[rstest]
fn test_fill_void_keeps_ledger_only_close_after_reopen(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    let position_id = PositionId::new("P-LEDGER-FEE");
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));

    let make_fill = |timestamp: u64, side: OrderSide| {
        let mut fill = make_fill_for_account(
            &instrument_audusd,
            account_id,
            side,
            Quantity::from("100"),
            Price::from("1.00"),
            position_id,
        );
        fill.client_order_id = ClientOrderId::new(format!("O-{timestamp}"));
        fill.trade_id = TradeId::new(format!("T-{timestamp}"));
        fill.event_id = UUID4::new();
        fill.ts_event = UnixNanos::from(timestamp);
        fill
    };

    let mut first = make_fill(7, OrderSide::Buy);
    first.commission = Some(Money::from("1.23 USD"));
    let mut position = Position::new(&instrument_audusd, first.clone());
    position.apply(&make_fill(8, OrderSide::Buy));
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    void_position_fill(&mut portfolio, &mut position, &first);

    let usd = Currency::USD();
    let fee_close = (position_id, UnixNanos::from(7), -1.23);
    assert_eq!(portfolio.recorded_realized_pnls()[&usd], [fee_close]);
    assert_eq!(
        portfolio
            .cache()
            .borrow()
            .position_snapshot_count(&position_id),
        0
    );

    position.apply(&make_fill(9, OrderSide::Sell));
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionClosed(get_closed_position(
        &position,
    )));
    portfolio
        .cache()
        .borrow_mut()
        .snapshot_position(&position)
        .unwrap();

    let mut reopening = make_fill(10, OrderSide::Buy);
    position = Position::new(&instrument_audusd, reopening.clone());
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position)
        .unwrap();
    reopening.last_qty = Quantity::from("50");
    void_position_fill(&mut portfolio, &mut position, &reopening);

    let second_close = (position_id, UnixNanos::from(9), 0.0);
    let open = (position_id, UnixNanos::from(10), 0.0);
    assert_eq!(
        portfolio.recorded_realized_pnls()[&usd],
        [fee_close, second_close]
    );
    assert_eq!(
        portfolio.analyzer().trade_pnl_records(Some(&usd)),
        Some(vec![fee_close, second_close, open])
    );
}

#[rstest]
#[case::with_intermediate_close([OrderSide::Sell, OrderSide::Buy])]
#[case::without_intermediate_close([OrderSide::Buy, OrderSide::Sell])]
fn test_closed_position_repeated_fill_corrections_keep_cycle_identity(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    #[case] sides: [OrderSide; 2],
) {
    let account_id = AccountId::new("SIM-001");
    let position_id = PositionId::new("P-REPEATED-CORRECTIONS");
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));

    let fills: Vec<_> = [OrderSide::Buy, OrderSide::Sell, sides[0], sides[1]]
        .into_iter()
        .enumerate()
        .map(|(index, side)| {
            let mut fill = make_fill_for_account(
                &instrument_audusd,
                account_id,
                side,
                Quantity::from("100"),
                Price::from("1.00"),
                position_id,
            );
            fill.client_order_id = ClientOrderId::new(format!("O-{index}"));
            fill.trade_id = TradeId::new(format!("T-{index}"));
            fill.event_id = UUID4::new();
            fill.ts_event = UnixNanos::from(11);
            fill
        })
        .collect();

    let mut position = Position::new(&instrument_audusd, fills[0].clone());
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    position.apply(&fills[1]);
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionClosed(get_closed_position(
        &position,
    )));
    let expected = vec![(position_id, UnixNanos::from(11), 0.0)];
    assert_eq!(
        portfolio.recorded_realized_pnls()[&Currency::USD()],
        expected
    );

    for (void_index, replacement_index) in [(1, 2), (0, 3)] {
        void_position_fill(&mut portfolio, &mut position, &fills[void_index]);
        position.apply(&fills[replacement_index]);
        portfolio
            .cache()
            .borrow_mut()
            .update_position(&position)
            .unwrap();

        let event = if position.is_closed() {
            PositionEvent::PositionClosed(get_closed_position(&position))
        } else {
            PositionEvent::PositionChanged(get_changed_position(&position))
        };

        portfolio.update_position(&event);
    }

    assert_eq!(position.ts_opened, UnixNanos::from(11));
    assert_eq!(position.ts_closed, Some(UnixNanos::from(11)));
    assert_eq!(position.realized_pnl, Some(Money::from("0.00 USD")));
    assert_eq!(
        portfolio.recorded_realized_pnls()[&Currency::USD()],
        expected
    );
    assert_eq!(
        portfolio.analyzer().realized_pnls(Some(&Currency::USD())),
        Some(expected)
    );
}

fn void_position_fill(portfolio: &mut Portfolio, position: &mut Position, fill: &OrderFilled) {
    void_position_fill_with_commission(portfolio, position, fill, None);
}

fn void_position_fill_with_commission(
    portfolio: &mut Portfolio,
    position: &mut Position,
    fill: &OrderFilled,
    commission_voided: Option<Money>,
) {
    apply_position_fill_void(position, fill, commission_voided);
    portfolio
        .cache()
        .borrow_mut()
        .update_position(position)
        .unwrap();

    let event = if position.is_closed() {
        PositionEvent::PositionClosed(get_closed_position(position))
    } else {
        PositionEvent::PositionChanged(get_changed_position(position))
    };

    portfolio.update_position(&event);
}

fn apply_position_fill_void(
    position: &mut Position,
    fill: &OrderFilled,
    commission_voided: Option<Money>,
) -> (OrderFillVoided, Option<Money>) {
    let correction = OrderFillVoidedSpec::builder()
        .instrument_id(fill.instrument_id)
        .client_order_id(fill.client_order_id)
        .venue_order_id(fill.venue_order_id)
        .account_id(fill.account_id)
        .trade_id(fill.trade_id)
        .voided_qty(fill.last_qty)
        .order_side(fill.order_side)
        .order_type(fill.order_type)
        .last_px(fill.last_px)
        .currency(fill.currency)
        .liquidity_side(fill.liquidity_side)
        .maybe_commission_voided(commission_voided)
        .event_id(UUID4::new())
        .build();
    let closed_pnl = position
        .apply_fill_void(correction.clone(), fill.last_qty, commission_voided)
        .unwrap();
    (correction, closed_pnl)
}

#[rstest]
fn test_order_fill_endpoint_updates_account_balance_before_position_close(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-01234");
    let account_state = AccountState::new(
        account_id,
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::new(1_000_000.0, Currency::USD()),
            Money::zero(Currency::USD()),
            Money::new(1_000_000.0, Currency::USD()),
        )],
        vec![],
        true,
        uuid4(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::USD()),
    );

    portfolio.update_account(&account_state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100000"))
        .build();
    let order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("100000"))
        .build();

    portfolio
        .cache()
        .borrow_mut()
        .add_order(order1.clone(), None, None, true)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order2.clone(), None, None, true)
        .unwrap();

    let fill1 = build_order_filled(
        order1.trader_id(),
        order1.strategy_id(),
        order1.instrument_id(),
        order1.client_order_id(),
        VenueOrderId::new("123456"),
        account_id,
        TradeId::new("1"),
        order1.order_side(),
        order1.order_type(),
        order1.quantity(),
        Price::new(1.00000, 5),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("P-123456")),
        Some(Money::new(2.0, Currency::USD())),
    );
    let mut position = Position::new(&instrument_audusd, fill1);

    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let quote_tick = get_quote_tick(&instrument_audusd, 1.00000, 1.00001, 1.0, 1.0);
    portfolio
        .cache()
        .borrow_mut()
        .add_quote(quote_tick)
        .unwrap();
    portfolio.update_quote_tick(&quote_tick);

    let fill2 = build_order_filled(
        order2.trader_id(),
        order2.strategy_id(),
        order2.instrument_id(),
        order2.client_order_id(),
        VenueOrderId::new("789012"),
        account_id,
        TradeId::new("2"),
        order2.order_side(),
        order2.order_type(),
        order2.quantity(),
        Price::new(1.00010, 5),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("P-123456")),
        Some(Money::new(2.0, Currency::USD())),
    );

    msgbus::send_order_event(
        MessagingSwitchboard::portfolio_update_order(),
        OrderEventAny::Filled(fill2.clone()),
    );

    assert_eq!(
        usd_balance_total(&portfolio, account_id),
        Money::new(1_000_008.0, Currency::USD())
    );

    position.apply(&fill2);
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position)
        .unwrap();

    portfolio.update_order(&OrderEventAny::Filled(fill2));

    assert_eq!(
        usd_balance_total(&portfolio, account_id),
        Money::new(1_000_008.0, Currency::USD())
    );
}

#[rstest]
fn test_order_fill_endpoint_updates_account_balance_before_position_reverse(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-01234");
    let account_state = AccountState::new(
        account_id,
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::new(1_000_000.0, Currency::USD()),
            Money::zero(Currency::USD()),
            Money::new(1_000_000.0, Currency::USD()),
        )],
        vec![],
        true,
        uuid4(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::USD()),
    );

    portfolio.update_account(&account_state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100000"))
        .build();
    let order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("150000"))
        .build();

    portfolio
        .cache()
        .borrow_mut()
        .add_order(order1.clone(), None, None, true)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order2.clone(), None, None, true)
        .unwrap();

    let fill1 = build_order_filled(
        order1.trader_id(),
        order1.strategy_id(),
        order1.instrument_id(),
        order1.client_order_id(),
        VenueOrderId::new("123456"),
        account_id,
        TradeId::new("1"),
        order1.order_side(),
        order1.order_type(),
        order1.quantity(),
        Price::new(1.00000, 5),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("P-123456")),
        Some(Money::new(2.0, Currency::USD())),
    );
    let mut position = Position::new(&instrument_audusd, fill1);

    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let quote_tick = get_quote_tick(&instrument_audusd, 1.00000, 1.00001, 1.0, 1.0);
    portfolio
        .cache()
        .borrow_mut()
        .add_quote(quote_tick)
        .unwrap();
    portfolio.update_quote_tick(&quote_tick);

    let fill2 = build_order_filled(
        order2.trader_id(),
        order2.strategy_id(),
        order2.instrument_id(),
        order2.client_order_id(),
        VenueOrderId::new("789012"),
        account_id,
        TradeId::new("2"),
        order2.order_side(),
        order2.order_type(),
        order2.quantity(),
        Price::new(1.00010, 5),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("P-123456")),
        Some(Money::new(3.0, Currency::USD())),
    );

    msgbus::send_order_event(
        MessagingSwitchboard::portfolio_update_order(),
        OrderEventAny::Filled(fill2.clone()),
    );

    assert_eq!(
        usd_balance_total(&portfolio, account_id),
        Money::new(1_000_007.0, Currency::USD())
    );

    position.apply(&fill2);
    assert_eq!(position.side, PositionSide::Short);
    assert_eq!(position.quantity, Quantity::from("50000"));

    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position)
        .unwrap();

    portfolio.update_order(&OrderEventAny::Filled(fill2));

    assert_eq!(
        usd_balance_total(&portfolio, account_id),
        Money::new(1_000_007.0, Currency::USD())
    );
}

#[rstest]
fn test_several_positions_with_different_instruments_updates_portfolio(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    instrument_gbpusd: InstrumentAny,
) {
    let account_state = get_margin_account(None);
    portfolio.update_account(&account_state);

    // Create Order
    let order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100000"))
        .build();
    let order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100000"))
        .build();
    let order3 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_gbpusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100000"))
        .build();
    let order4 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_gbpusd.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("100000"))
        .build();

    let fill1 = build_order_filled(
        order1.trader_id(),
        StrategyId::new("S-1"),
        order1.instrument_id(),
        order1.client_order_id(),
        VenueOrderId::new("123456"),
        AccountId::new("SIM-001"),
        TradeId::new("1"),
        order1.order_side(),
        order1.order_type(),
        order1.quantity(),
        Price::new(1.0, 0),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("P-1")),
        None,
    );
    let fill2 = build_order_filled(
        order2.trader_id(),
        StrategyId::new("S-1"),
        order2.instrument_id(),
        order2.client_order_id(),
        VenueOrderId::new("123456"),
        AccountId::new("SIM-001"),
        TradeId::new("2"),
        order2.order_side(),
        order2.order_type(),
        order2.quantity(),
        Price::new(1.0, 0),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("P-2")),
        None,
    );
    let fill3 = build_order_filled(
        order3.trader_id(),
        StrategyId::new("S-1"),
        order3.instrument_id(),
        order3.client_order_id(),
        VenueOrderId::new("123456"),
        AccountId::new("SIM-001"),
        TradeId::new("3"),
        order3.order_side(),
        order3.order_type(),
        order3.quantity(),
        Price::new(1.0, 0),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("P-3")),
        None,
    );
    let fill4 = build_order_filled(
        order4.trader_id(),
        StrategyId::new("S-1"),
        order4.instrument_id(),
        order4.client_order_id(),
        VenueOrderId::new("123456"),
        AccountId::new("SIM-001"),
        TradeId::new("4"),
        order4.order_side(),
        order4.order_type(),
        order4.quantity(),
        Price::new(1.0, 0),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("P-4")),
        None,
    );

    let position1 = Position::new(&instrument_audusd, fill1);
    let position2 = Position::new(&instrument_audusd, fill2);
    let mut position3 = Position::new(&instrument_gbpusd, fill3);

    let last_audusd = get_quote_tick(&instrument_audusd, 0.80501, 0.80505, 1.0, 1.0);
    let last_gbpusd = get_quote_tick(&instrument_gbpusd, 1.30315, 1.30317, 1.0, 1.0);

    portfolio
        .cache()
        .borrow_mut()
        .add_quote(last_audusd)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_quote(last_gbpusd)
        .unwrap();
    portfolio.update_quote_tick(&last_audusd);
    portfolio.update_quote_tick(&last_gbpusd);

    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position1, OmsType::Hedging)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position2, OmsType::Hedging)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position3, OmsType::Hedging)
        .unwrap();

    let position_opened1 = get_open_position(&position1);
    let position_opened2 = get_open_position(&position2);
    let position_opened3 = get_open_position(&position3);

    portfolio.update_position(&PositionEvent::PositionOpened(position_opened1));
    portfolio.update_position(&PositionEvent::PositionOpened(position_opened2));
    portfolio.update_position(&PositionEvent::PositionOpened(position_opened3));

    let position_closed3 = get_close_position(&position3);
    position3.apply(&fill4);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position3, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionClosed(position_closed3));
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_state.account_id)
        .unwrap()
        .set_calculate_account_state(true);
    portfolio.initialize_positions();

    assert_eq!(
        portfolio
            .net_exposures(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(200000.00)
    );
    assert!(
        portfolio
            .unrealized_pnls(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .is_zero(),
    );
    assert!(
        portfolio
            .realized_pnls(&Venue::test_default(), None, None)
            .unwrap()
            .get(&Currency::USD())
            .unwrap()
            .is_zero(),
    );
    assert_eq!(
        portfolio.instrument_maintenance_margins(&Venue::test_default(), None),
        IndexMap::from([(instrument_audusd.id(), Money::from("6000.00 USD"))])
    );
}

#[rstest]
fn test_realized_pnl_with_missing_exchange_rate_returns_none(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let mut cache = portfolio.cache().borrow_mut();
    cache.add_instrument(instrument_audusd.clone()).unwrap();

    let account_id = AccountId::new("SIM-001");
    let account_state = AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::new(100_000.0, Currency::EUR()),
            Money::zero(Currency::EUR()),
            Money::new(100_000.0, Currency::EUR()),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::EUR()),
    );
    cache.add_account(account_state.into()).unwrap();

    let position_id = PositionId::new("P-001");

    let filled = build_order_filled(
        TraderId::new("TRADER-001"),
        StrategyId::new("S-001"),
        instrument_audusd.id(),
        ClientOrderId::new("O-001"),
        VenueOrderId::new("V-001"),
        account_id,
        TradeId::new("T-001"),
        OrderSide::Buy,
        OrderType::Market,
        Quantity::new(10000.0, 0),
        Price::new(0.6789, 4),
        Currency::AUD(),
        LiquiditySide::Taker,
        Some(position_id),
        Some(Money::new(1000.0, Currency::AUD())),
    );

    let position = Position::new(&instrument_audusd, filled);
    cache.add_position(&position, OmsType::Netting).unwrap();
    drop(cache);

    let result = portfolio.realized_pnl(&instrument_audusd.id());

    assert_eq!(result, None);
    assert_eq!(portfolio.realized_pnl(&instrument_audusd.id()), None);

    let instrument_usdeur = InstrumentAny::CurrencyPair(default_fx_ccy(
        Symbol::from("USD/EUR"),
        Some(Venue::test_default()),
    ));
    let quote = get_quote_tick(&instrument_usdeur, 0.9, 0.9, 1.0, 1.0);
    {
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_instrument(instrument_usdeur).unwrap();
        cache.add_quote(quote).unwrap();
    }

    assert_eq!(
        portfolio.realized_pnl(&instrument_audusd.id()),
        Some(Money::zero(Currency::EUR()))
    );
}

#[rstest]
fn test_realized_pnl_with_missing_exchange_rate_for_closed_snapshot_returns_none(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from("100000.00 EUR"),
            Money::zero(Currency::EUR()),
            Money::from("100000.00 EUR"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::EUR()),
    ));
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00"),
        PositionId::new("P-MISSING-CLOSED-XRATE"),
    );
    let mut position = Position::new(&instrument_audusd, fill);
    position.side = PositionSide::Flat;
    position.ts_closed = Some(UnixNanos::from(1));
    position.realized_pnl = Some(Money::from("10.00 USD"));
    portfolio
        .cache()
        .borrow_mut()
        .snapshot_position(&position)
        .unwrap();
    let active_fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00"),
        PositionId::new("P-ACTIVE-NETTING-XRATE"),
    );
    let active_position = Position::new(&instrument_audusd, active_fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&active_position, OmsType::Netting)
        .unwrap();

    let result = portfolio.realized_pnl(&instrument_audusd.id());

    assert_eq!(result, None);
}

#[rstest]
fn test_realized_pnl_outside_money_bounds_returns_none(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));

    for (side, position_id) in [
        (OrderSide::Buy, PositionId::new("P-REALIZED-MAX-1")),
        (OrderSide::Sell, PositionId::new("P-REALIZED-MAX-2")),
    ] {
        let fill = make_fill_for_account(
            &instrument_audusd,
            account_id,
            side,
            Quantity::from("1"),
            Price::from("1.00"),
            position_id,
        );
        let mut position = Position::new(&instrument_audusd, fill);
        position.realized_pnl = Some(Money::new(MONEY_MAX, Currency::USD()));
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
    }

    let result = portfolio.realized_pnl(&instrument_audusd.id());

    assert_eq!(result, None);
}

#[rstest]
fn test_realized_pnl_overflow_marks_position_calculations_pending(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00"),
        PositionId::new("P-REALIZED-MAX-1"),
    );
    let mut position = Position::new(&instrument_audusd, fill);
    position.realized_pnl = Some(Money::from("10.00 USD"));
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    assert_eq!(
        portfolio.realized_pnl(&instrument_audusd.id()),
        Some(Money::from("10.00 USD"))
    );

    position.realized_pnl = Some(Money::new(MONEY_MAX, Currency::USD()));
    let second_fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Sell,
        Quantity::from("1"),
        Price::from("1.00"),
        PositionId::new("P-REALIZED-MAX-2"),
    );
    let mut second_position = Position::new(&instrument_audusd, second_fill);
    second_position.realized_pnl = Some(Money::new(MONEY_MAX, Currency::USD()));
    let quote = get_quote_tick(&instrument_audusd, 1.0, 1.0, 1.0, 1.0);

    {
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_quote(quote).unwrap();
        cache.update_position(&position).unwrap();
        cache
            .add_position(&second_position, OmsType::Hedging)
            .unwrap();
    }
    portfolio.update_position(&PositionEvent::PositionChanged(get_changed_position(
        &position,
    )));
    portfolio.update_quote_tick(&quote);

    assert!(portfolio.is_initialized());
    assert_eq!(portfolio.realized_pnl(&instrument_audusd.id()), None);
}

#[rstest]
fn test_position_event_captures_realized_pnl_xrate_for_historical_currency(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    let usd = Currency::USD();
    let eur = Currency::EUR();
    let account_id = AccountId::new("SIM-001");
    let config = PortfolioConfig::builder()
        .use_mark_xrates(true)
        .equity_curve(false)
        .build()
        .unwrap();
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    simple_cache.set_mark_xrate(usd, eur, 0.9);

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );

    let balance = Money::from("1000.00 EUR");
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(balance, Money::zero(eur), balance)],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        Some(eur),
    ));

    let position_id = PositionId::new("P-HISTORICAL-USD");
    let qty = Quantity::from("10");
    let buy = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        qty,
        Price::from("1.00000"),
        position_id,
    );
    let sell = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Sell,
        qty,
        Price::from("2.00000"),
        position_id,
    );
    let mut position = Position::new(&instrument_audusd, buy);
    position.apply(&sell);

    let InstrumentAny::CurrencyPair(mut redefined) = instrument_audusd else {
        unreachable!();
    };

    redefined.quote_currency = eur;
    let instrument = InstrumentAny::CurrencyPair(redefined);

    {
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_position(&position, OmsType::Hedging).unwrap();
        cache.add_instrument(instrument).unwrap();
    }

    portfolio.update_position(&PositionEvent::PositionClosed(get_close_position(
        &position,
    )));
    portfolio.cache().borrow_mut().clear_mark_xrates();

    assert_eq!(
        portfolio.realized_pnl(&position.instrument_id),
        Some(Money::from("9.00 EUR"))
    );
}

#[rstest]
fn test_realized_pnl_currency_conversion_overflow_returns_none(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let config = PortfolioConfig::builder()
        .use_mark_xrates(true)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from("100000.00 EUR"),
            Money::zero(Currency::EUR()),
            Money::from("100000.00 EUR"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::EUR()),
    ));
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00"),
        PositionId::new("P-REALIZED-XRATE-OVERFLOW"),
    );
    let mut position = Position::new(&instrument_audusd, fill);
    position.realized_pnl = Some(Money::new(MONEY_MAX, Currency::USD()));
    {
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_position(&position, OmsType::Netting).unwrap();
        cache.set_mark_xrate(Currency::USD(), Currency::EUR(), 1e20);
    }

    let result = portfolio.realized_pnl(&instrument_audusd.id());

    assert_eq!(result, None);
}

#[rstest]
fn test_query_target_currency_converts_all_pnl_and_exposure_results(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    simple_cache.set_mark_xrate(Currency::USD(), Currency::EUR(), 0.5);
    let config = PortfolioConfig::builder()
        .use_mark_xrates(true)
        .convert_to_account_base_currency(true)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from("100000.00 GBP"),
            Money::zero(Currency::GBP()),
            Money::from("100000.00 GBP"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::GBP()),
    ));

    let quote = get_quote_tick(&instrument_audusd, 110.0, 111.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("2"),
        Price::new(100.0, 0),
        PositionId::new("P-TARGET-CURRENCY"),
    );
    let mut position = Position::new(&instrument_audusd, fill);
    position.realized_pnl = Some(Money::from("10.00 USD"));
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let instrument_id = instrument_audusd.id();
    let venue = instrument_id.venue;
    let eur = Currency::EUR();
    let realized = Money::from("5.00 EUR");
    let unrealized = Money::from("10.00 EUR");
    let total = Money::from("15.00 EUR");
    let exposure = Money::from("110.00 EUR");

    assert_eq!(
        portfolio.realized_pnl_for_account(&instrument_id, Some(&account_id), Some(eur)),
        Some(realized)
    );
    assert_eq!(
        portfolio.unrealized_pnl_for_account(&instrument_id, None, Some(&account_id), Some(eur),),
        Some(unrealized)
    );
    assert_eq!(
        portfolio.total_pnl_for_account(&instrument_id, None, Some(&account_id), Some(eur),),
        Some(total)
    );
    assert_eq!(
        portfolio.net_exposure(&instrument_id, None, Some(&account_id), Some(eur)),
        Some(exposure)
    );
    assert_eq!(
        portfolio.realized_pnls(&venue, Some(&account_id), Some(eur)),
        Some(IndexMap::from([(eur, realized)]))
    );
    assert_eq!(
        portfolio.unrealized_pnls(&venue, Some(&account_id), Some(eur)),
        Some(IndexMap::from([(eur, unrealized)]))
    );
    assert_eq!(
        portfolio.total_pnls(&venue, Some(&account_id), Some(eur)),
        Some(IndexMap::from([(eur, total)]))
    );
    assert_eq!(
        portfolio.net_exposures(&venue, Some(&account_id), Some(eur)),
        Some(IndexMap::from([(eur, exposure)]))
    );

    portfolio.cache().borrow_mut().clear_mark_xrates();
    assert_eq!(
        portfolio.realized_pnl_for_account(&instrument_id, Some(&account_id), Some(eur)),
        None,
        "an explicit conversion must not reuse a stale exchange rate",
    );
    assert_eq!(
        portfolio.unrealized_pnl_for_account(&instrument_id, None, Some(&account_id), Some(eur)),
        None,
        "an explicit conversion must not reuse a stale exchange rate",
    );
    assert_eq!(
        portfolio.total_pnl_for_account(&instrument_id, None, Some(&account_id), Some(eur)),
        None,
        "an explicit conversion must not reuse a stale exchange rate",
    );
    assert_eq!(
        portfolio.net_exposure(&instrument_id, None, Some(&account_id), Some(eur)),
        None,
        "an explicit conversion must not reuse a stale exchange rate",
    );
    assert_eq!(
        portfolio.realized_pnls(&venue, Some(&account_id), Some(eur)),
        None,
        "an explicit conversion must not reuse a stale exchange rate",
    );
    assert_eq!(
        portfolio.unrealized_pnls(&venue, Some(&account_id), Some(eur)),
        None,
        "an explicit conversion must not reuse a stale exchange rate",
    );
    assert_eq!(
        portfolio.total_pnls(&venue, Some(&account_id), Some(eur)),
        None,
        "an explicit conversion must not reuse a stale exchange rate",
    );
    assert_eq!(
        portfolio.net_exposures(&venue, Some(&account_id), Some(eur)),
        None,
        "an explicit conversion must not reuse a stale exchange rate",
    );

    let jpy = Currency::JPY();
    assert_eq!(
        portfolio.realized_pnl_for_account(&instrument_id, Some(&account_id), Some(jpy)),
        None
    );
    assert_eq!(
        portfolio.unrealized_pnl_for_account(&instrument_id, None, Some(&account_id), Some(jpy),),
        None
    );
    assert_eq!(
        portfolio.total_pnl_for_account(&instrument_id, None, Some(&account_id), Some(jpy),),
        None
    );
    assert_eq!(
        portfolio.net_exposure(&instrument_id, None, Some(&account_id), Some(jpy)),
        None
    );
    assert_eq!(
        portfolio.realized_pnls(&venue, Some(&account_id), Some(jpy)),
        None
    );
    assert_eq!(
        portfolio.unrealized_pnls(&venue, Some(&account_id), Some(jpy)),
        None
    );
    assert_eq!(
        portfolio.total_pnls(&venue, Some(&account_id), Some(jpy)),
        None
    );
    assert_eq!(
        portfolio.net_exposures(&venue, Some(&account_id), Some(jpy)),
        None
    );
}

#[rstest]
fn test_price_overrides_are_fresh_and_leave_cached_query_values_unchanged(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));
    let quote = get_quote_tick(&instrument_audusd, 110.0, 111.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("2"),
        Price::new(100.0, 0),
        PositionId::new("P-PRICE-OVERRIDE"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let instrument_id = instrument_audusd.id();
    let cached_unrealized = portfolio.unrealized_pnl(&instrument_id).unwrap();
    let cached_total = portfolio.total_pnl(&instrument_id).unwrap();
    let cached_exposure = portfolio
        .net_exposure(&instrument_id, None, None, None)
        .unwrap();
    assert_eq!(cached_unrealized, Money::from("20.00 USD"));
    assert_eq!(cached_total, Money::from("20.00 USD"));
    assert_eq!(cached_exposure, Money::from("220.00 USD"));

    let price = Some(Price::new(120.0, 0));
    assert_eq!(
        portfolio.unrealized_pnl_for_account(&instrument_id, price, None, None),
        Some(Money::from("40.00 USD"))
    );
    assert_eq!(
        portfolio.total_pnl_for_account(&instrument_id, price, None, None),
        Some(Money::from("40.00 USD"))
    );
    assert_eq!(
        portfolio.net_exposure(&instrument_id, price, None, None),
        Some(Money::from("240.00 USD"))
    );
    assert_eq!(
        portfolio.unrealized_pnl(&instrument_id),
        Some(cached_unrealized)
    );
    assert_eq!(portfolio.total_pnl(&instrument_id), Some(cached_total));
    assert_eq!(
        portfolio.net_exposure(&instrument_id, None, None, None),
        Some(cached_exposure)
    );
}

#[rstest]
fn test_unrealized_pnl_and_net_exposure_conversion_overflow_return_none(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    simple_cache.set_mark_xrate(Currency::USD(), Currency::EUR(), 1e20);
    let config = PortfolioConfig::builder()
        .use_mark_xrates(true)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));
    let quote = get_quote_tick(&instrument_audusd, 2.0, 2.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00"),
        PositionId::new("P-UNREALIZED-XRATE-OVERFLOW"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let instrument_id = instrument_audusd.id();
    let venue = instrument_id.venue;
    let eur = Currency::EUR();

    assert_eq!(
        portfolio.unrealized_pnl_for_account(&instrument_id, None, Some(&account_id), Some(eur)),
        None
    );
    assert_eq!(
        portfolio.unrealized_pnls(&venue, Some(&account_id), Some(eur)),
        None
    );
    assert_eq!(
        portfolio.total_pnl_for_account(&instrument_id, None, Some(&account_id), Some(eur)),
        None
    );
    assert_eq!(
        portfolio.total_pnls(&venue, Some(&account_id), Some(eur)),
        None
    );
    assert_eq!(
        portfolio.net_exposure(&instrument_id, None, Some(&account_id), Some(eur)),
        None
    );
    assert_eq!(
        portfolio.net_exposures(&venue, Some(&account_id), Some(eur)),
        None
    );
}

#[rstest]
fn test_total_pnl_overflow_fails_when_components_are_valid(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));
    let quote = get_quote_tick(&instrument_audusd, 2.0, 2.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00"),
        PositionId::new("P-TOTAL-PNL-OVERFLOW"),
    );
    let max = Money::new(MONEY_MAX, Currency::USD());
    let mut position = Position::new(&instrument_audusd, fill);
    position.realized_pnl = Some(max);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let instrument_id = instrument_audusd.id();
    let venue = instrument_id.venue;
    let unrealized = Money::from("1.00 USD");

    assert_eq!(
        portfolio.realized_pnl_for_account(&instrument_id, Some(&account_id), None),
        Some(max)
    );
    assert_eq!(
        portfolio.unrealized_pnl_for_account(&instrument_id, None, Some(&account_id), None),
        Some(unrealized)
    );
    assert_eq!(
        portfolio.total_pnl_for_account(&instrument_id, None, Some(&account_id), None),
        None
    );
    assert_eq!(
        portfolio.realized_pnls(&venue, Some(&account_id), None),
        Some(IndexMap::from([(Currency::USD(), max)]))
    );
    assert_eq!(
        portfolio.unrealized_pnls(&venue, Some(&account_id), None),
        Some(IndexMap::from([(Currency::USD(), unrealized)]))
    );
    assert_eq!(portfolio.total_pnls(&venue, Some(&account_id), None), None);
}

#[rstest]
fn test_realized_pnls_overflow_fails_without_partial_currency_totals(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    instrument_gbpusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));

    for (instrument, position_id) in [
        (&instrument_audusd, PositionId::new("P-AGGREGATE-MAX-A")),
        (&instrument_gbpusd, PositionId::new("P-AGGREGATE-MAX-B")),
    ] {
        let fill = make_fill_for_account(
            instrument,
            account_id,
            OrderSide::Buy,
            Quantity::from("1"),
            Price::from("1.00"),
            position_id,
        );
        let mut position = Position::new(instrument, fill);
        position.realized_pnl = Some(Money::new(MONEY_MAX, Currency::USD()));
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
    }

    assert_eq!(
        portfolio.realized_pnls(&Venue::test_default(), Some(&account_id), None),
        None
    );
    assert_eq!(
        portfolio.total_pnls(&Venue::test_default(), Some(&account_id), None),
        None
    );
}

#[rstest]
fn test_realized_pnl_snapshot_aggregation_overflow_returns_none(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00"),
        PositionId::new("P-SNAPSHOT-OVERFLOW"),
    );
    let mut position = Position::new(&instrument_audusd, fill);
    {
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_position(&position, OmsType::Hedging).unwrap();
        position.realized_pnl = Some(Money::new(MONEY_MAX, Currency::USD()));
        cache.snapshot_position(&position).unwrap();
        cache.snapshot_position(&position).unwrap();
    }

    assert_eq!(
        portfolio.realized_pnl_for_account(&instrument_audusd.id(), Some(&account_id), None,),
        None,
    );
}

#[rstest]
fn test_snapshot_aggregation_overflow_is_account_local_and_recovers_after_settlement(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_a = AccountId::new("SIM-001");
    let account_b = AccountId::new("SIM-002");
    portfolio.update_account(&get_cash_account(Some(account_a.as_str())));
    portfolio.update_account(&get_cash_account(Some(account_b.as_str())));

    let fill_a = make_fill_for_account(
        &instrument_audusd,
        account_a,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00"),
        PositionId::new("P-SNAPSHOT-OVERFLOW-A"),
    );
    let mut position_a = Position::new(&instrument_audusd, fill_a);
    position_a.realized_pnl = Some(Money::new(MONEY_MAX, Currency::USD()));
    let fill_b = make_fill_for_account(
        &instrument_audusd,
        account_b,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00"),
        PositionId::new("P-SNAPSHOT-VALID-B"),
    );
    let mut position_b = Position::new(&instrument_audusd, fill_b);
    position_b.realized_pnl = Some(Money::from("7.00 USD"));
    {
        let mut cache = portfolio.cache().borrow_mut();
        cache.snapshot_position(&position_a).unwrap();
        cache.snapshot_position(&position_a).unwrap();
        cache.snapshot_position(&position_b).unwrap();
        position_a.realized_pnl = None;
        position_b.realized_pnl = None;
        cache.add_position(&position_a, OmsType::Hedging).unwrap();
        cache.add_position(&position_b, OmsType::Hedging).unwrap();
    }

    let instrument_id = instrument_audusd.id();
    assert_eq!(
        portfolio.realized_pnl_for_account(&instrument_id, Some(&account_a), None),
        None
    );
    assert_eq!(
        portfolio.realized_pnl_for_account(&instrument_id, Some(&account_b), None),
        Some(Money::from("7.00 USD"))
    );
    assert_eq!(portfolio.realized_pnl(&instrument_id), None);

    portfolio
        .cache()
        .borrow_mut()
        .settle_position_snapshots(&position_a, Some(Money::from("3.00 USD")));

    assert_eq!(
        portfolio.realized_pnl_for_account(&instrument_id, Some(&account_a), None),
        Some(Money::from("3.00 USD"))
    );
    assert_eq!(
        portfolio.realized_pnl_for_account(&instrument_id, Some(&account_b), None),
        Some(Money::from("7.00 USD"))
    );
    assert_eq!(
        portfolio.realized_pnl(&instrument_id),
        Some(Money::from("10.00 USD"))
    );
}

// Snapshot PnL without NETTING cycle adjustment uses the same rate source as position PnL
// so the total cannot mix MARK and MID conversions.
#[rstest]
fn test_realized_pnl_snapshot_without_netting_position_uses_mark_xrate(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let config = PortfolioConfig::builder()
        .use_mark_xrates(true)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from("100000.00 EUR"),
            Money::zero(Currency::EUR()),
            Money::from("100000.00 EUR"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::EUR()),
    ));
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00"),
        PositionId::new("P-SNAPSHOT-MARK-XRATE"),
    );
    let mut position = Position::new(&instrument_audusd, fill);
    // Snapshot and live position both contribute, so the total only holds when the two
    // conversions share a rate source rather than splitting across MARK and MID.
    position.realized_pnl = Some(Money::from("50.00 USD"));
    let mut snapshotted = position.clone();
    snapshotted.realized_pnl = Some(Money::from("100.00 USD"));
    {
        let mut cache = portfolio.cache().borrow_mut();
        // HEDGING skips the NETTING closed-cycle adjustment
        cache.add_position(&position, OmsType::Hedging).unwrap();
        cache.snapshot_position(&snapshotted).unwrap();
        // No MID rate is seeded, so a MID lookup yields no rate at all.
        cache.set_mark_xrate(Currency::USD(), Currency::EUR(), 2.0);
    }

    let result = portfolio.realized_pnl(&instrument_audusd.id());

    assert_eq!(result, Some(Money::from("300.00 EUR")));
}

#[rstest]
fn test_portfolio_realized_pnl_with_position_snapshots_netting_oms(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    #[values(false, true)] snapshot_without_pnl: bool,
) {
    // Setup account
    let account_state = get_margin_account(None);
    portfolio.update_account(&account_state);

    // Create first position cycle - will be snapshotted
    let order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100000.00"))
        .build();

    let fill1 = build_order_filled(
        order1.trader_id(),
        order1.strategy_id(),
        order1.instrument_id(),
        order1.client_order_id(),
        VenueOrderId::new("1"),
        AccountId::new("SIM-001"),
        TradeId::new("1"),
        order1.order_side(),
        order1.order_type(),
        order1.quantity(),
        Price::from("0.80000"),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("AUDUSD-001")),
        Some(Money::from("2.0 USD")),
    );

    let mut position1 = Position::new(&instrument_audusd, fill1);

    // Add position to cache with NETTING OMS
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position1, OmsType::Netting)
        .unwrap();

    // Close the position
    let order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("100000.00"))
        .build();

    let fill2 = build_order_filled(
        order2.trader_id(),
        order2.strategy_id(),
        order2.instrument_id(),
        order2.client_order_id(),
        VenueOrderId::new("2"),
        AccountId::new("SIM-001"),
        TradeId::new("2"),
        order2.order_side(),
        order2.order_type(),
        order2.quantity(),
        Price::from("0.80020"), // 20 pips profit
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("AUDUSD-001")),
        Some(Money::from("2.0 USD")),
    );

    position1.apply(&fill2);

    // Snapshot the closed position
    portfolio
        .cache()
        .borrow_mut()
        .snapshot_position(&position1)
        .unwrap();

    // Update the position in cache (it's now closed)
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position1)
        .unwrap();

    // Create second position cycle with same ID (NETTING OMS behavior)
    let order3 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("50000.00"))
        .build();

    let fill3 = build_order_filled(
        order3.trader_id(),
        order3.strategy_id(),
        order3.instrument_id(),
        order3.client_order_id(),
        VenueOrderId::new("3"),
        AccountId::new("SIM-001"),
        TradeId::new("3"),
        order3.order_side(),
        order3.order_type(),
        order3.quantity(),
        Price::from("0.80050"),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("AUDUSD-001")), // Same position ID
        Some(Money::from("1.0 USD")),
    );

    let position2 = Position::new(&instrument_audusd, fill3);

    // Add new position with same ID
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position2, OmsType::Netting)
        .unwrap();

    if snapshot_without_pnl {
        let mut snapshot = position1.clone();
        snapshot.id = PositionId::new("P-WITHOUT-PNL");
        snapshot.realized_pnl = None;
        let mut cache = portfolio.cache().borrow_mut();
        cache.snapshot_position(&snapshot).unwrap();
        cache.add_position(&snapshot, OmsType::Netting).unwrap();
    }

    // Calculate realized PnL - should include snapshot PnL
    let realized_pnl = portfolio.realized_pnl(&instrument_audusd.id());

    // The archived cycle contributes 16 USD after commissions, and the new cycle's
    // opening commission contributes -1 USD, for a combined 15 USD.
    let pnl = realized_pnl.expect("realized_pnl should be Some");
    assert_eq!(pnl.currency, Currency::USD());
    assert_eq!(pnl, Money::from("15.00 USD"));
}

#[rstest]
fn test_portfolio_realized_pnl_with_multiple_snapshots_netting_oms(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    // Drives the multi-snapshot path through ensure_snapshot_pnls_cached_for:
    // with a fresh portfolio state prev_count is 0, so this exercises the incremental
    // branch via position_snapshots_from(pid, 0) with more than one frame.
    let account_state = get_margin_account(None);
    portfolio.update_account(&account_state);

    let order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100000.00"))
        .build();
    let fill1 = build_order_filled(
        order1.trader_id(),
        order1.strategy_id(),
        order1.instrument_id(),
        order1.client_order_id(),
        VenueOrderId::new("1"),
        AccountId::new("SIM-001"),
        TradeId::new("1"),
        order1.order_side(),
        order1.order_type(),
        order1.quantity(),
        Price::from("0.80000"),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("AUDUSD-MULTI")),
        Some(Money::from("2.0 USD")),
    );
    let mut position1 = Position::new(&instrument_audusd, fill1);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position1, OmsType::Netting)
        .unwrap();

    let order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("100000.00"))
        .build();
    let fill2 = build_order_filled(
        order2.trader_id(),
        order2.strategy_id(),
        order2.instrument_id(),
        order2.client_order_id(),
        VenueOrderId::new("2"),
        AccountId::new("SIM-001"),
        TradeId::new("2"),
        order2.order_side(),
        order2.order_type(),
        order2.quantity(),
        Price::from("0.80020"),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("AUDUSD-MULTI")),
        Some(Money::from("2.0 USD")),
    );
    position1.apply(&fill2);

    // Archive cycle 1, worth 20.00 less 4.00 commission
    portfolio
        .cache()
        .borrow_mut()
        .snapshot_position(&position1)
        .unwrap();

    // Cycle 2 on the same position id, worth a different 10.00 less 4.00 commission, so a rule
    // that keeps only one frame cannot be mistaken for one that sums them.
    let order3 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100000.00"))
        .build();
    let fill3 = build_order_filled(
        order3.trader_id(),
        order3.strategy_id(),
        order3.instrument_id(),
        order3.client_order_id(),
        VenueOrderId::new("3"),
        AccountId::new("SIM-001"),
        TradeId::new("3"),
        order3.order_side(),
        order3.order_type(),
        order3.quantity(),
        Price::from("0.80000"),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("AUDUSD-MULTI")),
        Some(Money::from("2.0 USD")),
    );
    let mut position2 = Position::new(&instrument_audusd, fill3);

    let order4 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("100000.00"))
        .build();
    let fill4 = build_order_filled(
        order4.trader_id(),
        order4.strategy_id(),
        order4.instrument_id(),
        order4.client_order_id(),
        VenueOrderId::new("4"),
        AccountId::new("SIM-001"),
        TradeId::new("4"),
        order4.order_side(),
        order4.order_type(),
        order4.quantity(),
        Price::from("0.80010"),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("AUDUSD-MULTI")),
        Some(Money::from("2.0 USD")),
    );
    position2.apply(&fill4);

    portfolio
        .cache()
        .borrow_mut()
        .snapshot_position(&position2)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position2)
        .unwrap();

    // Reopen the position in NETTING, so both archived cycles are prior cycles
    let order5 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("50000.00"))
        .build();
    let fill5 = build_order_filled(
        order5.trader_id(),
        order5.strategy_id(),
        order5.instrument_id(),
        order5.client_order_id(),
        VenueOrderId::new("5"),
        AccountId::new("SIM-001"),
        TradeId::new("5"),
        order5.order_side(),
        order5.order_type(),
        order5.quantity(),
        Price::from("0.80050"),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(PositionId::new("AUDUSD-MULTI")),
        Some(Money::from("1.0 USD")),
    );
    let position3 = Position::new(&instrument_audusd, fill5);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position3, OmsType::Netting)
        .unwrap();

    // Every prior cycle contributes, matching v1: 16.00 + 6.00 less the reopening commission.
    // Keeping only the newest frame would report 5.00, and dropping the frames entirely -1.00.
    let pnl = portfolio
        .realized_pnl(&instrument_audusd.id())
        .expect("realized_pnl should be Some");
    assert_eq!(pnl.currency, Currency::USD());
    assert_eq!(pnl, Money::from("21.00 USD"));
}

#[rstest]
fn test_realized_pnl_rejects_mixed_currency_snapshots(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00"),
        PositionId::new("P-MIXED-SNAPSHOT-CURRENCY"),
    );
    let mut position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    position.realized_pnl = Some(Money::from("10.00 USD"));
    portfolio
        .cache()
        .borrow_mut()
        .snapshot_position(&position)
        .unwrap();
    let initial_realized_pnl = portfolio.realized_pnl(&instrument_audusd.id());
    position.settlement_currency = Currency::EUR();
    position.realized_pnl = Some(Money::from("10.00 EUR"));
    portfolio
        .cache()
        .borrow_mut()
        .snapshot_position(&position)
        .unwrap();

    let mixed_realized_pnl = portfolio.realized_pnl(&instrument_audusd.id());

    assert_eq!(initial_realized_pnl, Some(Money::from("10.00 USD")));
    assert_eq!(mixed_realized_pnl, None);
}

/// Builds a cached NETTING position that is closed, with `prior_pnl` archived as an earlier
/// cycle and `closed_pnl` archived as its own final cycle, so the last frame repeats the
/// position's realized PnL.
fn add_closed_netting_position_with_snapshots(
    portfolio: &Portfolio,
    instrument: &InstrumentAny,
    account_id: AccountId,
    position_id: PositionId,
    archived_pnls: &[Money],
    closed_pnl: Money,
) {
    let fill = make_fill_for_account(
        instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00"),
        position_id,
    );
    let mut position = Position::new(instrument, fill);
    position.side = PositionSide::Flat;
    position.ts_closed = Some(UnixNanos::from(1));

    for archived_pnl in archived_pnls {
        position.realized_pnl = Some(*archived_pnl);
        portfolio
            .cache()
            .borrow_mut()
            .snapshot_position(&position)
            .unwrap();
    }

    // Matching the final archived entry models a cycle that was snapshotted; a different value
    // models one that closed without being snapshotted.
    position.realized_pnl = Some(closed_pnl);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
}

#[rstest]
#[case::without_snapshots(&[])]
#[case::snapshotted_final_cycle(&[Money::from("0.20 USD")])]
fn test_snapshot_retains_realized_pnl_after_instrument_purge(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    #[case] archived_pnls: &[Money],
) {
    let account_id = AccountId::new("SIM-001");
    let position_id = PositionId::new("P-CLOSED");
    portfolio.update_account(&get_margin_account(Some("SIM-001")));
    add_closed_netting_position_with_snapshots(
        &portfolio,
        &instrument_audusd,
        account_id,
        position_id,
        archived_pnls,
        Money::from("0.20 USD"),
    );

    // Refresh the cache indexes because the helper inserts an already-closed position
    let cache = Rc::clone(portfolio.cache());
    let position = cache.borrow().position_owned(&position_id).unwrap();
    cache.borrow_mut().update_position(&position).unwrap();

    let before = portfolio.build_snapshot(&account_id).unwrap();
    assert_eq!(before.realized_pnls, vec![Money::from("0.20 USD")]);

    cache.borrow_mut().purge_instrument(instrument_audusd.id());
    assert!(cache.borrow().instrument(&instrument_audusd.id()).is_none());

    let after = portfolio
        .build_snapshot(&account_id)
        .expect("instrument cleanup must preserve portfolio reporting");
    assert_eq!(after.realized_pnls, before.realized_pnls);
    assert_eq!(after.total_equity, before.total_equity);
    assert_eq!(
        portfolio.total_pnl(&instrument_audusd.id()),
        Some(Money::from("0.20 USD")),
    );
}

#[rstest]
fn test_realized_pnl_for_closed_cached_position_counts_final_cycle_once(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    #[values(OmsType::Netting, OmsType::Hedging)] oms_type: OmsType,
) {
    let account_state = get_margin_account(None);
    portfolio.update_account(&account_state);

    let position_id = PositionId::new("P-CLOSED-CACHED");
    add_closed_netting_position_with_snapshots(
        &portfolio,
        &instrument_audusd,
        AccountId::new("SIM-001"),
        position_id,
        &[Money::from("16.00 USD"), Money::from("6.00 USD")],
        Money::from("6.00 USD"),
    );
    let position = portfolio
        .cache()
        .borrow()
        .position_owned(&position_id)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, oms_type)
        .unwrap();

    let pnl = portfolio
        .realized_pnl(&instrument_audusd.id())
        .expect("realized_pnl should be Some");

    // The final cycle is both the last frame and the position's own realized PnL. Counting it
    // once gives 16.00 + 6.00; counting it twice would give 28.00.
    assert_eq!(pnl, Money::from("22.00 USD"));
}

#[rstest]
fn test_realized_pnl_for_closed_cached_netting_position_adds_unsnapshotted_final_cycle(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_state = get_margin_account(None);
    portfolio.update_account(&account_state);

    add_closed_netting_position_with_snapshots(
        &portfolio,
        &instrument_audusd,
        AccountId::new("SIM-001"),
        PositionId::new("P-CLOSED-UNSNAPSHOTTED"),
        &[Money::from("16.00 USD"), Money::from("6.00 USD")],
        Money::from("7.00 USD"),
    );

    let pnl = portfolio
        .realized_pnl(&instrument_audusd.id())
        .expect("realized_pnl should be Some");

    // The final cycle closed without being snapshotted, so no frame repeats it and every frame
    // contributes alongside it: 16.00 + 6.00 + 7.00.
    assert_eq!(pnl, Money::from("29.00 USD"));
}

#[rstest]
fn test_netting_cycles_with_equal_pnl_each_count_in_realized_pnls(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    #[values(false, true)] same_timestamps: bool,
    #[values(false, true)] rebuild: bool,
    #[values(false, true)] losing: bool,
) {
    let (entry_px, exit_px, fee, cycle_pnl, open_pnl, total_pnl) = if losing {
        (
            "105.00",
            "100.00",
            "2.00 USD",
            "-504.00 USD",
            "-506.00 USD",
            "-1008.00 USD",
        )
    } else {
        (
            "1.00",
            "1.10",
            "0.00 USD",
            "10.00 USD",
            "10.00 USD",
            "20.00 USD",
        )
    };

    let account_id = AccountId::new("SIM-001");
    let position_id = PositionId::new("P-EQUAL-PNL-CYCLES");
    let venue = instrument_audusd.id().venue;
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));
    let mut position: Option<Position> = None;

    for cycle in 0..2_u64 {
        let ts_offset = if same_timestamps { 0 } else { cycle * 10 };
        let mut opening_fill = make_fill_for_account(
            &instrument_audusd,
            account_id,
            OrderSide::Buy,
            Quantity::from("100"),
            Price::from(entry_px),
            position_id,
        );
        opening_fill.event_id = UUID4::new();
        opening_fill.trade_id = TradeId::new(format!("OPEN-{cycle}"));
        opening_fill.commission = Some(Money::from(fee));
        opening_fill.ts_event = UnixNanos::from(11 + ts_offset);

        if let Some(current) = position.as_mut() {
            // A NETTING reopen archives the closed cycle before the ID is reused
            portfolio
                .cache()
                .borrow_mut()
                .snapshot_position(current)
                .unwrap();
            current.apply(&opening_fill);
            portfolio
                .cache()
                .borrow_mut()
                .update_position(current)
                .unwrap();
        } else {
            let current = Position::new(&instrument_audusd, opening_fill);
            portfolio
                .cache()
                .borrow_mut()
                .add_position(&current, OmsType::Netting)
                .unwrap();
            position = Some(current);
        }

        let current = position.as_mut().unwrap();
        portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(current)));

        if cycle == 1 {
            // Aggregate the archived cycle while the second one is open
            assert_eq!(
                portfolio.realized_pnls(&venue, None, None).unwrap()[&Currency::USD()],
                Money::from(open_pnl),
            );

            if rebuild {
                // Settling any frame on the instrument makes the next calculation, here the
                // close, rebuild every per-position aggregate from scratch, and this frame sits
                // on another account so adds nothing to the total.
                portfolio.update_account(&get_margin_account(Some("SIM-002")));
                let other_fill = make_fill_for_account(
                    &instrument_audusd,
                    AccountId::new("SIM-002"),
                    OrderSide::Buy,
                    Quantity::from("1"),
                    Price::from("1.00"),
                    PositionId::new("P-OTHER-ACCOUNT"),
                );
                let mut other = Position::new(&instrument_audusd, other_fill);
                other.realized_pnl = Some(Money::from("0.00 USD"));
                let mut cache = portfolio.cache().borrow_mut();
                cache.snapshot_position(&other).unwrap();
                other.realized_pnl = None;
                cache.add_position(&other, OmsType::Netting).unwrap();
                cache.settle_position_snapshots(&other, Some(Money::from("0.00 USD")));
            }
        }

        let mut closing_fill = make_fill_for_account(
            &instrument_audusd,
            account_id,
            OrderSide::Sell,
            Quantity::from("100"),
            Price::from(exit_px),
            position_id,
        );
        closing_fill.event_id = UUID4::new();
        closing_fill.trade_id = TradeId::new(format!("CLOSE-{cycle}"));
        closing_fill.commission = Some(Money::from(fee));
        closing_fill.ts_event = UnixNanos::from(13 + ts_offset);
        current.apply(&closing_fill);
        assert_eq!(current.realized_pnl, Some(Money::from(cycle_pnl)));
        portfolio
            .cache()
            .borrow_mut()
            .update_position(current)
            .unwrap();
        portfolio.update_position(&PositionEvent::PositionClosed(get_closed_position(current)));
    }

    assert_eq!(
        portfolio.realized_pnls(&venue, None, None).unwrap()[&Currency::USD()],
        Money::from(total_pnl),
    );
    assert_eq!(
        portfolio
            .realized_pnls(&venue, Some(&account_id), None)
            .unwrap()[&Currency::USD()],
        Money::from(total_pnl),
    );
}

#[rstest]
fn test_realized_pnl_for_closed_cached_netting_position_adds_settled_frame_with_equal_pnl(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_state = get_margin_account(None);
    portfolio.update_account(&account_state);
    let position_id = PositionId::new("P-CLOSED-SETTLED");

    add_closed_netting_position_with_snapshots(
        &portfolio,
        &instrument_audusd,
        AccountId::new("SIM-001"),
        position_id,
        &[Money::from("3.00 USD"), Money::from("4.00 USD")],
        Money::from("7.00 USD"),
    );

    // A correction settles the earlier cycles into one frame worth what the final cycle realized
    let cache = Rc::clone(portfolio.cache());
    let position = cache.borrow().position_owned(&position_id).unwrap();
    cache
        .borrow_mut()
        .settle_position_snapshots(&position, Some(Money::from("7.00 USD")));

    let pnl = portfolio
        .realized_pnl(&instrument_audusd.id())
        .expect("realized_pnl should be Some");

    // The settled frame stands for the earlier cycles, never the final one: 7.00 + 7.00
    assert_eq!(pnl, Money::from("14.00 USD"));
}

#[rstest]
#[case::opening(["1.00", "2.00", "1.00", "3.00"], [2, 0], "100.00 USD")]
#[case::closing(["1.00", "2.00", "3.00", "2.00"], [3, 1], "200.00 USD")]
#[case::opening_and_closing(["1.00", "2.00", "3.00", "1.00"], [3, 0], "100.00 USD")]
fn test_realized_pnl_for_snapshotted_netting_cycle_preserves_identity_after_fill_voids(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    #[case] prices: [&str; 4],
    #[case] void_indices: [usize; 2],
    #[case] expected_pnl: &str,
    #[values(false, true)] same_timestamps: bool,
) {
    let account_id = AccountId::new("SIM-001");
    let position_id = PositionId::new("P-SNAPSHOT-FILL-VOIDS");
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));

    let fills: Vec<_> = [
        OrderSide::Buy,
        OrderSide::Buy,
        OrderSide::Sell,
        OrderSide::Sell,
    ]
    .into_iter()
    .zip(prices)
    .enumerate()
    .map(|(index, (side, price))| {
        let mut fill = make_fill_for_account(
            &instrument_audusd,
            account_id,
            side,
            Quantity::from("100"),
            Price::from(price),
            position_id,
        );
        fill.client_order_id = ClientOrderId::new(format!("O-VOID-{index}"));
        fill.trade_id = TradeId::new(format!("T-VOID-{index}"));
        fill.event_id = UUID4::new();
        fill.ts_event = UnixNanos::from(11 + if same_timestamps { 0 } else { index as u64 });
        fill
    })
    .collect();

    let expected_pnl = Money::from(expected_pnl);
    let expected_events: Vec<_> = fills
        .iter()
        .enumerate()
        .filter(|(index, _)| !void_indices.contains(index))
        .map(|(_, fill)| fill.clone())
        .collect();
    let mut position = Position::new(&instrument_audusd, fills[0].clone());
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    for fill in &fills[1..] {
        position.apply(fill);
    }

    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionClosed(get_closed_position(
        &position,
    )));
    portfolio
        .cache()
        .borrow_mut()
        .snapshot_position(&position)
        .unwrap();
    assert_eq!(
        portfolio.realized_pnl(&instrument_audusd.id()),
        Some(expected_pnl)
    );

    for index in void_indices {
        void_position_fill(&mut portfolio, &mut position, &fills[index]);
    }

    assert!(position.is_closed());
    assert_eq!(position.events, expected_events);
    assert_eq!(position.realized_pnl, Some(expected_pnl));
    assert_eq!(
        portfolio.realized_pnl(&instrument_audusd.id()),
        Some(expected_pnl)
    );
}

#[rstest]
#[case::opening_first([0, 1])]
#[case::closing_first([1, 0])]
fn test_snapshotted_netting_cycle_voiding_all_fills_counts_retained_fees_once(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    #[case] void_indices: [usize; 2],
) {
    let account_id = AccountId::new("SIM-001");
    let position_id = PositionId::new("P-VOID-ALL-FILLS");
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));

    let fills: Vec<_> = [OrderSide::Buy, OrderSide::Sell]
        .into_iter()
        .enumerate()
        .map(|(index, side)| {
            let mut fill = make_fill_for_account(
                &instrument_audusd,
                account_id,
                side,
                Quantity::from("100"),
                Price::from("1.00"),
                position_id,
            );
            fill.client_order_id = ClientOrderId::new(format!("O-VOID-ALL-{index}"));
            fill.trade_id = TradeId::new(format!("T-VOID-ALL-{index}"));
            fill.event_id = UUID4::new();
            fill.commission = Some(Money::from("2.00 USD"));
            fill
        })
        .collect();

    let mut position = Position::new(&instrument_audusd, fills[0].clone());
    position.apply(&fills[1]);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionClosed(get_closed_position(
        &position,
    )));
    let archived = portfolio
        .cache()
        .borrow_mut()
        .snapshot_position_encoded(&position)
        .unwrap();
    assert_eq!(
        portfolio.realized_pnl(&instrument_audusd.id()),
        Some(Money::from("-4.00 USD"))
    );

    void_position_fill(&mut portfolio, &mut position, &fills[void_indices[0]]);
    assert!(position.is_open());
    assert_eq!(
        portfolio.realized_pnl(&instrument_audusd.id()),
        position.realized_pnl
    );
    void_position_fill(&mut portfolio, &mut position, &fills[void_indices[1]]);

    // A restart restores the persisted frame that the first void superseded
    portfolio
        .cache()
        .borrow_mut()
        .restore_snapshot_blob(&archived.blob_ref, archived.blob)
        .unwrap();

    assert!(position.is_closed());
    assert!(position.events.is_empty());
    assert_eq!(position.realized_pnl, Some(Money::from("-4.00 USD")));
    assert_eq!(position.commissions(), vec![Money::from("4.00 USD")]);
    let snapshots = portfolio
        .cache()
        .borrow()
        .position_snapshots(Some(&position_id), None);
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].events, fills);
    assert_eq!(
        portfolio.realized_pnl(&instrument_audusd.id()),
        Some(Money::from("-4.00 USD"))
    );
}

#[rstest]
fn test_realized_pnl_for_closed_cached_netting_position_without_fills_counts_final_cycle_once(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_state = get_margin_account(None);
    portfolio.update_account(&account_state);
    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00"),
        PositionId::new("P-CLOSED-WITHOUT-FILLS"),
    );
    let mut position = Position::new(&instrument_audusd, fill);
    position.side = PositionSide::Flat;
    position.ts_closed = Some(UnixNanos::from(1));

    // A correction that voids every fill can leave a closed position with no fills and only
    // retained commission, which an archive then copies as its final frame.
    position.events.clear();
    for realized_pnl in ["16.00 USD", "6.00 USD"] {
        position.realized_pnl = Some(Money::from(realized_pnl));
        portfolio
            .cache()
            .borrow_mut()
            .snapshot_position(&position)
            .unwrap();
    }

    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    let pnl = portfolio
        .realized_pnl(&instrument_audusd.id())
        .expect("realized_pnl should be Some");

    // Without fills on either side the PnL decides, so the final cycle lands once: 16.00 + 6.00
    assert_eq!(pnl, Money::from("22.00 USD"));
}

#[rstest]
fn test_realized_pnl_for_closed_cached_netting_position_uses_mark_xrate(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    // Only a mark rate is available, so a MID-only lookup cannot convert
    simple_cache.set_mark_xrate(Currency::USD(), Currency::EUR(), 0.5);
    let config = PortfolioConfig::builder()
        .use_mark_xrates(true)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );

    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from("100000.00 EUR"),
            Money::zero(Currency::EUR()),
            Money::from("100000.00 EUR"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::EUR()),
    ));

    add_closed_netting_position_with_snapshots(
        &portfolio,
        &instrument_audusd,
        account_id,
        PositionId::new("P-CLOSED-CACHED-MARK-XRATE"),
        &[Money::from("16.00 USD"), Money::from("6.00 USD")],
        Money::from("6.00 USD"),
    );

    let pnl = portfolio
        .realized_pnl(&instrument_audusd.id())
        .expect("realized_pnl should convert through the mark rate");

    assert_eq!(pnl, Money::from("11.00 EUR"));
}

#[rstest]
fn test_realized_pnl_for_closed_cached_netting_position_without_base_conversion(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    simple_cache.set_mark_xrate(Currency::USD(), Currency::EUR(), 0.5);
    let config = PortfolioConfig::builder()
        .convert_to_account_base_currency(false)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );

    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from("100000.00 EUR"),
            Money::zero(Currency::EUR()),
            Money::from("100000.00 EUR"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::EUR()),
    ));

    add_closed_netting_position_with_snapshots(
        &portfolio,
        &instrument_audusd,
        account_id,
        PositionId::new("P-CLOSED-CACHED-NO-CONVERT"),
        &[Money::from("16.00 USD"), Money::from("6.00 USD")],
        Money::from("6.00 USD"),
    );

    let pnl = portfolio
        .realized_pnl(&instrument_audusd.id())
        .expect("realized_pnl should be Some");

    // Conversion is disabled, so the amounts stay at face value rather than halving, and stay
    // keyed by the position cost currency rather than the account base currency.
    assert_eq!(pnl, Money::from("22.00 USD"));
}

#[rstest]
fn test_pnls_and_exposure_without_base_conversion_keep_cost_currency(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    let venue = instrument_audusd.id().venue;
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    simple_cache
        .add_quote(get_quote_tick(&instrument_audusd, 110.0, 111.0, 1.0, 1.0))
        .unwrap();
    let config = PortfolioConfig::builder()
        .convert_to_account_base_currency(false)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from("1000.00 EUR"),
            Money::zero(Currency::EUR()),
            Money::from("1000.00 EUR"),
        )],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        Some(Currency::EUR()),
    ));
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-NATIVE-COST-CCY"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let unrealized = portfolio.unrealized_pnl(&instrument_audusd.id());
    let unrealized_by_currency = portfolio.unrealized_pnls(&venue, None, None);
    let exposure = portfolio.net_exposure(&instrument_audusd.id(), None, None, None);
    let exposure_by_currency = portfolio.net_exposures(&venue, None, None);

    // The account is EUR-based but conversion is disabled, so every value stays denominated in
    // the position cost currency instead of being relabelled with the account base currency.
    assert_eq!(unrealized, Some(Money::from("10.00 USD")));
    assert_eq!(
        unrealized_by_currency,
        Some(IndexMap::from([(
            Currency::USD(),
            Money::from("10.00 USD")
        )]))
    );
    assert_eq!(exposure, Some(Money::from("110.00 USD")));
    assert_eq!(
        exposure_by_currency,
        Some(IndexMap::from([(
            Currency::USD(),
            Money::from("110.00 USD")
        )]))
    );
}

#[rstest]
fn test_account_state_log_throttle_survives_regressing_ts_init(
    simple_cache: Cache,
    clock: VirtualClock,
) {
    let account_id = AccountId::new("SIM-001");
    let config = PortfolioConfig::builder()
        .min_account_state_logging_interval_ms(1_000)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );

    let account_state = |ts_init: u64| {
        AccountState::new(
            account_id,
            AccountType::Cash,
            vec![AccountBalance::new(
                Money::from("1000.00 USD"),
                Money::zero(Currency::USD()),
                Money::from("1000.00 USD"),
            )],
            vec![],
            true,
            UUID4::new(),
            ts_init.into(),
            ts_init.into(),
            Some(Currency::USD()),
        )
    };

    portfolio.update_account(&account_state(5_000_000_000));

    // An out-of-order event carrying an earlier `ts_init` must not underflow the throttle window
    let regressed = account_state(1_000_000_000);
    portfolio.update_account(&regressed);

    assert_eq!(
        portfolio
            .cache()
            .borrow()
            .account(&account_id)
            .and_then(|account| account.last_event())
            .map(|event| event.event_id),
        Some(regressed.event_id)
    );
}

fn make_fill_for_account(
    instrument: &InstrumentAny,
    account_id: AccountId,
    side: OrderSide,
    quantity: Quantity,
    price: Price,
    position_id: PositionId,
) -> OrderFilled {
    let tag = format!("{position_id}-{}-{quantity}", side.as_ref());
    OrderFilledSpec::builder()
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::new(format!("O-{tag}")))
        .venue_order_id(VenueOrderId::new(format!("V-{tag}")))
        .account_id(account_id)
        .trade_id(TradeId::new(format!("T-{tag}")))
        .order_side(side)
        .last_qty(quantity)
        .last_px(price)
        .currency(instrument.settlement_currency())
        .position_id(position_id)
        .build()
}

#[rstest]
fn test_net_exposures_filters_by_account_id(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_a = AccountId::new("SIM-001");
    let account_b = AccountId::new("SIM-002");

    let state_a = get_cash_account(Some("SIM-001"));
    let state_b = get_cash_account(Some("SIM-002"));
    portfolio.update_account(&state_a);
    portfolio.update_account(&state_b);

    let last = get_quote_tick(&instrument_audusd, 0.8, 0.801, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(last).unwrap();
    portfolio.update_quote_tick(&last);

    // Account A: long 100_000 AUD/USD
    let fill_a = make_fill_for_account(
        &instrument_audusd,
        account_a,
        OrderSide::Buy,
        Quantity::from("100000"),
        Price::new(0.8, instrument_audusd.price_precision()),
        PositionId::new("P-A"),
    );
    let pos_a = Position::new(&instrument_audusd, fill_a);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_a, OmsType::Hedging)
        .unwrap();
    let opened_a = get_open_position(&pos_a);
    portfolio.update_position(&PositionEvent::PositionOpened(opened_a));

    // Account B: long 50_000 AUD/USD
    let fill_b = make_fill_for_account(
        &instrument_audusd,
        account_b,
        OrderSide::Buy,
        Quantity::from("50000"),
        Price::new(0.8, instrument_audusd.price_precision()),
        PositionId::new("P-B"),
    );
    let pos_b = Position::new(&instrument_audusd, fill_b);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_b, OmsType::Hedging)
        .unwrap();
    let opened_b = get_open_position(&pos_b);
    portfolio.update_position(&PositionEvent::PositionOpened(opened_b));

    let venue = Venue::test_default();

    assert_eq!(
        portfolio.net_exposures(&venue, None, None),
        Some(IndexMap::from([(
            Currency::USD(),
            Money::from("150000.00 USD"),
        )])),
    );
    assert_eq!(
        portfolio.net_exposures(&venue, Some(&account_a), None),
        Some(IndexMap::from([(
            Currency::USD(),
            Money::from("100000.00 USD"),
        )])),
    );
    assert_eq!(
        portfolio.net_exposures(&venue, Some(&account_b), None),
        Some(IndexMap::from([(
            Currency::USD(),
            Money::from("50000.00 USD"),
        )])),
    );
}

#[rstest]
fn test_net_exposure_filters_by_account_id(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_a = AccountId::new("SIM-001");
    let account_b = AccountId::new("SIM-002");

    let state_a = get_cash_account(Some("SIM-001"));
    let state_b = get_cash_account(Some("SIM-002"));
    portfolio.update_account(&state_a);
    portfolio.update_account(&state_b);

    let last = get_quote_tick(&instrument_audusd, 0.8, 0.801, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(last).unwrap();
    portfolio.update_quote_tick(&last);

    // Account A: long 100_000
    let fill_a = make_fill_for_account(
        &instrument_audusd,
        account_a,
        OrderSide::Buy,
        Quantity::from("100000"),
        Price::new(0.8, instrument_audusd.price_precision()),
        PositionId::new("P-A2"),
    );
    let pos_a = Position::new(&instrument_audusd, fill_a);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_a, OmsType::Hedging)
        .unwrap();
    let opened_a = get_open_position(&pos_a);
    portfolio.update_position(&PositionEvent::PositionOpened(opened_a));

    // Account B: long 50_000
    let fill_b = make_fill_for_account(
        &instrument_audusd,
        account_b,
        OrderSide::Buy,
        Quantity::from("50000"),
        Price::new(0.8, instrument_audusd.price_precision()),
        PositionId::new("P-B2"),
    );
    let pos_b = Position::new(&instrument_audusd, fill_b);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_b, OmsType::Hedging)
        .unwrap();
    let opened_b = get_open_position(&pos_b);
    portfolio.update_position(&PositionEvent::PositionOpened(opened_b));

    let instrument_id = instrument_audusd.id();

    // No filter: both accounts
    let all = portfolio
        .net_exposure(&instrument_id, None, None, None)
        .unwrap();

    // Filter account A
    let a_only = portfolio
        .net_exposure(&instrument_id, None, Some(&account_a), None)
        .unwrap();

    // Filter account B
    let b_only = portfolio
        .net_exposure(&instrument_id, None, Some(&account_b), None)
        .unwrap();

    assert_eq!(all, Money::from("150000.00 USD"));
    assert_eq!(a_only, Money::from("100000.00 USD"));
    assert_eq!(b_only, Money::from("50000.00 USD"));
}

#[rstest]
fn test_net_exposure_nets_long_and_short_same_instrument(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some("SIM-001")));

    let quote = QuoteTick::new(
        instrument_audusd.id(),
        Price::new(0.8, instrument_audusd.price_precision()),
        Price::new(0.801, instrument_audusd.price_precision()),
        Quantity::new(1.0, 0),
        Quantity::new(1.0, 0),
        0.into(),
        0.into(),
    );
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let fill_long = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("100000"),
        Price::new(0.8, instrument_audusd.price_precision()),
        PositionId::new("P-LONG"),
    );
    let pos_long = Position::new(&instrument_audusd, fill_long);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_long, OmsType::Hedging)
        .unwrap();
    let opened_long = get_open_position(&pos_long);
    portfolio.update_position(&PositionEvent::PositionOpened(opened_long));

    let fill_short = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Sell,
        Quantity::from("50000"),
        Price::new(0.801, instrument_audusd.price_precision()),
        PositionId::new("P-SHORT"),
    );
    let pos_short = Position::new(&instrument_audusd, fill_short);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_short, OmsType::Hedging)
        .unwrap();
    let opened_short = get_open_position(&pos_short);
    portfolio.update_position(&PositionEvent::PositionOpened(opened_short));

    // Net exposure = |100_000 x 0.800 (bid) - 50_000 x 0.801 (ask)| = 39_950 USD
    let net = portfolio
        .net_exposure(&instrument_audusd.id(), None, None, None)
        .unwrap();
    assert_eq!(net, Money::new(39_950.0, Currency::USD()));
}

#[rstest]
fn test_net_exposures_nets_long_and_short_same_instrument(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some("SIM-001")));

    let quote = QuoteTick::new(
        instrument_audusd.id(),
        Price::new(0.8, instrument_audusd.price_precision()),
        Price::new(0.801, instrument_audusd.price_precision()),
        Quantity::new(1.0, 0),
        Quantity::new(1.0, 0),
        0.into(),
        0.into(),
    );
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let fill_long = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("100000"),
        Price::new(0.8, instrument_audusd.price_precision()),
        PositionId::new("P-LONG"),
    );
    let pos_long = Position::new(&instrument_audusd, fill_long);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_long, OmsType::Hedging)
        .unwrap();
    let opened_long = get_open_position(&pos_long);
    portfolio.update_position(&PositionEvent::PositionOpened(opened_long));

    let fill_short = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Sell,
        Quantity::from("50000"),
        Price::new(0.801, instrument_audusd.price_precision()),
        PositionId::new("P-SHORT"),
    );
    let pos_short = Position::new(&instrument_audusd, fill_short);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_short, OmsType::Hedging)
        .unwrap();
    let opened_short = get_open_position(&pos_short);
    portfolio.update_position(&PositionEvent::PositionOpened(opened_short));

    // Net exposure = |100_000 x 0.800 (bid) - 50_000 x 0.801 (ask)| = 39_950 USD
    let exposures = portfolio
        .net_exposures(&Venue::test_default(), None, None)
        .unwrap();
    assert_eq!(
        exposures.get(&Currency::USD()),
        Some(&Money::new(39_950.0, Currency::USD()))
    );
}

#[rstest]
fn test_net_exposure_short_only_returns_positive_magnitude(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some("SIM-001")));

    let quote = QuoteTick::new(
        instrument_audusd.id(),
        Price::new(0.8, instrument_audusd.price_precision()),
        Price::new(0.801, instrument_audusd.price_precision()),
        Quantity::new(1.0, 0),
        Quantity::new(1.0, 0),
        0.into(),
        0.into(),
    );
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let fill_short = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Sell,
        Quantity::from("50000"),
        Price::new(0.801, instrument_audusd.price_precision()),
        PositionId::new("P-SHORT"),
    );
    let pos_short = Position::new(&instrument_audusd, fill_short);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_short, OmsType::Hedging)
        .unwrap();
    let opened_short = get_open_position(&pos_short);
    portfolio.update_position(&PositionEvent::PositionOpened(opened_short));

    // Exposure magnitude = 50_000 x 0.801 (ask) = 40_050 USD
    let net = portfolio
        .net_exposure(&instrument_audusd.id(), None, None, None)
        .unwrap();
    assert_eq!(net, Money::new(40_050.0, Currency::USD()));
}

#[rstest]
fn test_net_exposure_fully_hedged_nets_spread_residual(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some("SIM-001")));

    let quote = QuoteTick::new(
        instrument_audusd.id(),
        Price::new(0.8, instrument_audusd.price_precision()),
        Price::new(0.801, instrument_audusd.price_precision()),
        Quantity::new(1.0, 0),
        Quantity::new(1.0, 0),
        0.into(),
        0.into(),
    );
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let fill_long = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("50000"),
        Price::new(0.8, instrument_audusd.price_precision()),
        PositionId::new("P-LONG"),
    );
    let pos_long = Position::new(&instrument_audusd, fill_long);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_long, OmsType::Hedging)
        .unwrap();
    let opened_long = get_open_position(&pos_long);
    portfolio.update_position(&PositionEvent::PositionOpened(opened_long));

    let fill_short = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Sell,
        Quantity::from("50000"),
        Price::new(0.8, instrument_audusd.price_precision()),
        PositionId::new("P-SHORT"),
    );
    let pos_short = Position::new(&instrument_audusd, fill_short);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_short, OmsType::Hedging)
        .unwrap();
    let opened_short = get_open_position(&pos_short);
    portfolio.update_position(&PositionEvent::PositionOpened(opened_short));

    // 50_000 x 0.800 (bid) - 50_000 x 0.801 (ask) nets to -50 USD
    let net = portfolio
        .net_exposure(&instrument_audusd.id(), None, None, None)
        .unwrap();
    assert_eq!(net, Money::new(50.0, Currency::USD()));

    let exposures = portfolio
        .net_exposures(&Venue::test_default(), None, None)
        .unwrap();
    assert_eq!(
        exposures.get(&Currency::USD()),
        Some(&Money::new(50.0, Currency::USD()))
    );
    assert_eq!(
        portfolio.net_exposure(
            &instrument_audusd.id(),
            Some(Price::from("1.00000")),
            None,
            Some(Currency::JPY()),
        ),
        Some(Money::zero(Currency::JPY())),
    );
}

#[rstest]
fn test_net_exposures_skips_zero_net_instrument(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some("SIM-001")));

    let quote = QuoteTick::new(
        instrument_audusd.id(),
        Price::new(0.8, instrument_audusd.price_precision()),
        Price::new(0.8, instrument_audusd.price_precision()),
        Quantity::new(1.0, 0),
        Quantity::new(1.0, 0),
        0.into(),
        0.into(),
    );
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let fill_long = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("50000"),
        Price::new(0.8, instrument_audusd.price_precision()),
        PositionId::new("P-LONG"),
    );
    let pos_long = Position::new(&instrument_audusd, fill_long);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_long, OmsType::Hedging)
        .unwrap();
    let opened_long = get_open_position(&pos_long);
    portfolio.update_position(&PositionEvent::PositionOpened(opened_long));

    let fill_short = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Sell,
        Quantity::from("50000"),
        Price::new(0.8, instrument_audusd.price_precision()),
        PositionId::new("P-SHORT"),
    );
    let pos_short = Position::new(&instrument_audusd, fill_short);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_short, OmsType::Hedging)
        .unwrap();
    let opened_short = get_open_position(&pos_short);
    portfolio.update_position(&PositionEvent::PositionOpened(opened_short));

    // Opposing 50_000 positions at one price net to exactly zero
    let net = portfolio
        .net_exposure(&instrument_audusd.id(), None, None, None)
        .unwrap();
    assert_eq!(net, Money::zero(Currency::USD()));

    // A fully hedged instrument contributes no exposure entry
    let exposures = portfolio
        .net_exposures(&Venue::test_default(), None, None)
        .unwrap();
    assert!(!exposures.contains_key(&Currency::USD()));
}

#[rstest]
fn test_net_exposures_does_not_net_across_instruments(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    instrument_gbpusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some("SIM-001")));

    let quote_audusd = QuoteTick::new(
        instrument_audusd.id(),
        Price::new(0.8, instrument_audusd.price_precision()),
        Price::new(0.801, instrument_audusd.price_precision()),
        Quantity::new(1.0, 0),
        Quantity::new(1.0, 0),
        0.into(),
        0.into(),
    );
    portfolio
        .cache()
        .borrow_mut()
        .add_quote(quote_audusd)
        .unwrap();
    portfolio.update_quote_tick(&quote_audusd);

    let quote_gbpusd = QuoteTick::new(
        instrument_gbpusd.id(),
        Price::new(1.3, instrument_gbpusd.price_precision()),
        Price::new(1.301, instrument_gbpusd.price_precision()),
        Quantity::new(1.0, 0),
        Quantity::new(1.0, 0),
        0.into(),
        0.into(),
    );
    portfolio
        .cache()
        .borrow_mut()
        .add_quote(quote_gbpusd)
        .unwrap();
    portfolio.update_quote_tick(&quote_gbpusd);

    let fill_long = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("100000"),
        Price::new(0.8, instrument_audusd.price_precision()),
        PositionId::new("P-LONG"),
    );
    let pos_long = Position::new(&instrument_audusd, fill_long);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_long, OmsType::Hedging)
        .unwrap();
    let opened_long = get_open_position(&pos_long);
    portfolio.update_position(&PositionEvent::PositionOpened(opened_long));

    let fill_short = make_fill_for_account(
        &instrument_gbpusd,
        account_id,
        OrderSide::Sell,
        Quantity::from("50000"),
        Price::new(1.301, instrument_gbpusd.price_precision()),
        PositionId::new("P-SHORT"),
    );
    let pos_short = Position::new(&instrument_gbpusd, fill_short);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_short, OmsType::Hedging)
        .unwrap();
    let opened_short = get_open_position(&pos_short);
    portfolio.update_position(&PositionEvent::PositionOpened(opened_short));

    // Per-instrument magnitudes sum without cross-instrument netting:
    // |100_000 x 0.800| + |-50_000 x 1.301| = 80_000 + 65_050 = 145_050 USD
    let exposures = portfolio
        .net_exposures(&Venue::test_default(), None, None)
        .unwrap();
    assert_eq!(
        exposures.get(&Currency::USD()),
        Some(&Money::new(145_050.0, Currency::USD()))
    );
}

#[rstest]
fn test_default_pnl_queries_ignore_cross_account_instrument_caches(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    simple_cache.set_mark_xrate(Currency::USD(), Currency::EUR(), 0.5);
    let config = PortfolioConfig::builder()
        .use_mark_xrates(true)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );
    let account_a = AccountId::new("SIM-001");
    let account_b = AccountId::new("SIM-002");
    for (account_id, currency) in [(account_a, Currency::USD()), (account_b, Currency::EUR())] {
        portfolio.update_account(&AccountState::new(
            account_id,
            AccountType::Margin,
            vec![AccountBalance::new(
                Money::new(100_000.0, currency),
                Money::zero(currency),
                Money::new(100_000.0, currency),
            )],
            vec![],
            true,
            uuid4(),
            0.into(),
            0.into(),
            Some(currency),
        ));
    }

    let quote = get_quote_tick(&instrument_audusd, 2.0, 2.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    for (account_id, quantity, realized_pnl, position_id) in [
        (
            account_a,
            Quantity::from("2"),
            Money::from("4.00 USD"),
            PositionId::new("P-CACHE-ACCOUNT-A"),
        ),
        (
            account_b,
            Quantity::from("1"),
            Money::from("2.00 USD"),
            PositionId::new("P-CACHE-ACCOUNT-B"),
        ),
    ] {
        let fill = make_fill_for_account(
            &instrument_audusd,
            account_id,
            OrderSide::Buy,
            quantity,
            Price::new(1.0, 0),
            position_id,
        );
        let mut position = Position::new(&instrument_audusd, fill);
        position.realized_pnl = Some(realized_pnl);
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
        portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));
    }

    let instrument_id = instrument_audusd.id();
    let venue = instrument_id.venue;
    assert_eq!(portfolio.unrealized_pnl(&instrument_id), None);
    assert_eq!(portfolio.realized_pnl(&instrument_id), None);
    assert_eq!(portfolio.total_pnl(&instrument_id), None);
    assert_eq!(
        portfolio.unrealized_pnls(&venue, None, None),
        Some(IndexMap::from([
            (Currency::USD(), Money::from("2.00 USD")),
            (Currency::EUR(), Money::from("0.50 EUR")),
        ])),
    );
    assert_eq!(
        portfolio.realized_pnls(&venue, None, None),
        Some(IndexMap::from([
            (Currency::USD(), Money::from("4.00 USD")),
            (Currency::EUR(), Money::from("1.00 EUR")),
        ])),
    );
    assert_eq!(
        portfolio.total_pnls(&venue, None, None),
        Some(IndexMap::from([
            (Currency::USD(), Money::from("6.00 USD")),
            (Currency::EUR(), Money::from("1.50 EUR")),
        ])),
    );
    assert_eq!(
        portfolio.total_pnl_for_account(&instrument_id, None, None, Some(Currency::EUR()),),
        Some(Money::from("4.50 EUR")),
    );
}

#[rstest]
fn test_unrealized_pnl_filters_by_account_id(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_a = AccountId::new("SIM-001");
    let account_b = AccountId::new("SIM-002");

    let state_a = get_cash_account(Some("SIM-001"));
    let state_b = get_cash_account(Some("SIM-002"));
    portfolio.update_account(&state_a);
    portfolio.update_account(&state_b);

    let last = get_quote_tick(&instrument_audusd, 0.9, 0.901, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(last).unwrap();
    portfolio.update_quote_tick(&last);

    let fill_a = make_fill_for_account(
        &instrument_audusd,
        account_a,
        OrderSide::Buy,
        Quantity::from("100000"),
        Price::new(0.8, instrument_audusd.price_precision()),
        PositionId::new("P-A3"),
    );
    let pos_a = Position::new(&instrument_audusd, fill_a);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_a, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&pos_a)));

    let fill_b = make_fill_for_account(
        &instrument_audusd,
        account_b,
        OrderSide::Buy,
        Quantity::from("50000"),
        Price::new(0.8, instrument_audusd.price_precision()),
        PositionId::new("P-B3"),
    );
    let pos_b = Position::new(&instrument_audusd, fill_b);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_b, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&pos_b)));

    let instrument_id = instrument_audusd.id();
    let all = portfolio.unrealized_pnl(&instrument_id).unwrap();
    let a_only = portfolio
        .unrealized_pnl_for_account(&instrument_id, None, Some(&account_a), None)
        .unwrap();
    let b_only = portfolio
        .unrealized_pnl_for_account(&instrument_id, None, Some(&account_b), None)
        .unwrap();
    let total_all = portfolio.total_pnl(&instrument_id).unwrap();
    let total_a = portfolio
        .total_pnl_for_account(&instrument_id, None, Some(&account_a), None)
        .unwrap();
    let total_b = portfolio
        .total_pnl_for_account(&instrument_id, None, Some(&account_b), None)
        .unwrap();

    assert_eq!(all.currency, Currency::USD());
    assert_eq!(a_only.currency, Currency::USD());
    assert_eq!(b_only.currency, Currency::USD());
    assert_eq!(total_all.currency, Currency::USD());
    assert_eq!(total_a.currency, Currency::USD());
    assert_eq!(total_b.currency, Currency::USD());
    assert_eq!(a_only.as_decimal(), dec!(2.0) * b_only.as_decimal());
    assert_eq!(all.as_decimal(), a_only.as_decimal() + b_only.as_decimal());
    assert_eq!(total_a.as_decimal(), dec!(2.0) * total_b.as_decimal());
    assert_eq!(
        total_all.as_decimal(),
        total_a.as_decimal() + total_b.as_decimal()
    );
}

#[rstest]
fn test_realized_pnl_filters_by_account_id(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_a = AccountId::new("SIM-001");
    let account_b = AccountId::new("SIM-002");

    let state_a = get_cash_account(Some("SIM-001"));
    let state_b = get_cash_account(Some("SIM-002"));
    portfolio.update_account(&state_a);
    portfolio.update_account(&state_b);

    let position_id_a = PositionId::new("P-RA");
    let fill_a_open = make_fill_for_account(
        &instrument_audusd,
        account_a,
        OrderSide::Buy,
        Quantity::from("100000"),
        Price::new(0.80000, instrument_audusd.price_precision()),
        position_id_a,
    );
    let mut pos_a = Position::new(&instrument_audusd, fill_a_open);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_a, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&pos_a)));
    let fill_a_close = make_fill_for_account(
        &instrument_audusd,
        account_a,
        OrderSide::Sell,
        Quantity::from("100000"),
        Price::new(0.80100, instrument_audusd.price_precision()),
        position_id_a,
    );
    pos_a.apply(&fill_a_close);
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&pos_a)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionClosed(get_close_position(&pos_a)));

    let position_id_b = PositionId::new("P-RB");
    let fill_b_open = make_fill_for_account(
        &instrument_audusd,
        account_b,
        OrderSide::Buy,
        Quantity::from("50000"),
        Price::new(0.80000, instrument_audusd.price_precision()),
        position_id_b,
    );
    let mut pos_b = Position::new(&instrument_audusd, fill_b_open);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos_b, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&pos_b)));
    let fill_b_close = make_fill_for_account(
        &instrument_audusd,
        account_b,
        OrderSide::Sell,
        Quantity::from("50000"),
        Price::new(0.80100, instrument_audusd.price_precision()),
        position_id_b,
    );
    pos_b.apply(&fill_b_close);
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&pos_b)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionClosed(get_close_position(&pos_b)));

    let instrument_id = instrument_audusd.id();
    let all = portfolio.realized_pnl(&instrument_id).unwrap();
    let a_only = portfolio
        .realized_pnl_for_account(&instrument_id, Some(&account_a), None)
        .unwrap();
    let b_only = portfolio
        .realized_pnl_for_account(&instrument_id, Some(&account_b), None)
        .unwrap();

    assert_eq!(all.currency, Currency::USD());
    assert_eq!(a_only.currency, Currency::USD());
    assert_eq!(b_only.currency, Currency::USD());
    assert_eq!(a_only.as_decimal(), dec!(2.0) * b_only.as_decimal());
    assert_eq!(all.as_decimal(), a_only.as_decimal() + b_only.as_decimal());
}

#[rstest]
fn test_net_exposure_queries_with_nonexistent_account_return_none(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let state = get_cash_account(Some("SIM-001"));
    portfolio.update_account(&state);

    let last = get_quote_tick(&instrument_audusd, 0.8, 0.801, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(last).unwrap();
    portfolio.update_quote_tick(&last);

    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Buy,
        Quantity::from("100000"),
        Price::new(0.8, instrument_audusd.price_precision()),
        PositionId::new("P-1"),
    );
    let pos = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&pos, OmsType::Hedging)
        .unwrap();
    let opened = get_open_position(&pos);
    portfolio.update_position(&PositionEvent::PositionOpened(opened));

    // Query with an account that doesn't exist returns None
    let bogus = AccountId::new("SIM-999");
    assert_eq!(
        portfolio.net_exposures(&Venue::test_default(), Some(&bogus), None),
        None,
    );
    assert_eq!(
        portfolio.net_exposure(&instrument_audusd.id(), None, Some(&bogus), None),
        None,
    );
}

#[rstest]
fn test_equity_cash_account_long_position(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let state = get_cash_account(Some("SIM-001"));
    portfolio.update_account(&state);

    // `get_quote_tick` / `make_fill_for_account` here ignore the instrument precision
    // and use 0 decimals, so choose integer-clean inputs.
    let last = get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(last).unwrap();
    portfolio.update_quote_tick(&last);

    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-EQ1"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    let opened = get_open_position(&position);
    portfolio.update_position(&PositionEvent::PositionOpened(opened));

    // mark_value = qty (1) * bid (100) = 100 USD, balance.total = 10 USD
    let mark_values = portfolio.mark_values(&Venue::test_default(), None);
    assert_eq!(
        mark_values.get(&Currency::USD()).unwrap().as_decimal(),
        dec!(100.0)
    );

    let equity = portfolio.equity(&Venue::test_default(), None);
    assert_eq!(
        equity.get(&Currency::USD()).unwrap().as_decimal(),
        dec!(110.0)
    );
}

#[rstest]
#[case(true, dec!(120))]
#[case(false, dec!(100))]
fn test_mark_values_follow_mark_price_policy(
    #[case] use_default: bool,
    #[case] expected: Decimal,
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let config = (!use_default).then(|| {
        PortfolioConfig::builder()
            .use_mark_prices(false)
            .build()
            .unwrap()
    });
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        config,
    );
    portfolio.update_account(&get_cash_account(Some("SIM-001")));

    let quote = get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0);
    let mark = MarkPriceUpdate::new(
        instrument_audusd.id(),
        Price::new(120.0, 0),
        0.into(),
        0.into(),
    );
    {
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_quote(quote).unwrap();
        cache.add_mark_price(mark).unwrap();
    }
    portfolio.update_quote_tick(&quote);

    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new(format!("P-MARK-POLICY-{use_default}")),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let mark_values = portfolio.mark_values(&Venue::test_default(), None);

    assert_eq!(mark_values[&Currency::USD()].as_decimal(), expected);
}

#[rstest]
#[case(OrderSide::Buy, 0.0, dec!(1), dec!(900), dec!(100))]
#[case(OrderSide::Sell, 2.0, dec!(1), dec!(1_100), dec!(-101))]
fn test_equity_multi_currency_cash_fill_counts_credited_asset_once(
    #[case] side: OrderSide,
    #[case] starting_aud: f64,
    #[case] expected_aud: Decimal,
    #[case] expected_usd: Decimal,
    #[case] expected_mark: Decimal,
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    let aud = Currency::AUD();
    let usd = Currency::USD();
    let state = AccountState::new(
        account_id,
        AccountType::Cash,
        vec![
            AccountBalance::new(
                Money::new(starting_aud, aud),
                Money::zero(aud),
                Money::new(starting_aud, aud),
            ),
            AccountBalance::new(
                Money::new(1_000.0, usd),
                Money::zero(usd),
                Money::new(1_000.0, usd),
            ),
        ],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        None,
    );
    portfolio.update_account(&state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let quote = get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        side,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new(format!("P-MULTI-EQUITY-{side}")),
    );
    let position = Position::new(&instrument_audusd, fill.clone());
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_order(&OrderEventAny::Filled(fill));
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let account = portfolio
        .cache()
        .borrow()
        .account_owned(&account_id)
        .unwrap();
    let balances = account.balances_total();
    let mark_values = portfolio.mark_values(&Venue::test_default(), Some(&account_id));
    let equity = portfolio.equity(&Venue::test_default(), Some(&account_id));
    let snapshot = portfolio.build_snapshot(&account_id).unwrap();
    let snapshot_equity: IndexMap<Currency, Money> = snapshot
        .total_equity
        .into_iter()
        .map(|money| (money.currency, money))
        .collect();

    assert_eq!(balances[&aud].as_decimal(), expected_aud);
    assert_eq!(balances[&usd].as_decimal(), expected_usd);
    assert_eq!(mark_values[&usd].as_decimal(), expected_mark);
    assert_eq!(equity[&aud].as_decimal(), expected_aud);
    assert_eq!(equity[&usd].as_decimal(), expected_usd);
    assert_eq!(snapshot_equity[&aud].as_decimal(), expected_aud);
    assert_eq!(snapshot_equity[&usd].as_decimal(), expected_usd);
}

#[rstest]
#[case(OrderSide::Buy, 0.0, dec!(1), dec!(900), dec!(100))]
#[case(OrderSide::Sell, 2.0, dec!(1), dec!(1_100), dec!(-101))]
fn test_equity_multi_currency_wallet_fill_counts_credited_asset_once(
    #[case] side: OrderSide,
    #[case] starting_aud: f64,
    #[case] expected_aud: Decimal,
    #[case] expected_usd: Decimal,
    #[case] expected_mark: Decimal,
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("WALLET-001");
    let aud = Currency::AUD();
    let usd = Currency::USD();
    let state = AccountState::new(
        account_id,
        AccountType::Wallet,
        vec![
            AccountBalance::new(
                Money::new(starting_aud, aud),
                Money::zero(aud),
                Money::new(starting_aud, aud),
            ),
            AccountBalance::new(
                Money::new(1_000.0, usd),
                Money::zero(usd),
                Money::new(1_000.0, usd),
            ),
        ],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        None,
    );
    portfolio.update_account(&state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let quote = get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        side,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new(format!("P-MULTI-EQUITY-WALLET-{side}")),
    );
    let position = Position::new(&instrument_audusd, fill.clone());
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_order(&OrderEventAny::Filled(fill));
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let account = portfolio
        .cache()
        .borrow()
        .account_owned(&account_id)
        .unwrap();
    let balances = account.balances_total();
    let mark_values = portfolio.mark_values(&Venue::test_default(), Some(&account_id));
    let equity = portfolio.equity(&Venue::test_default(), Some(&account_id));
    let snapshot = portfolio.build_snapshot(&account_id).unwrap();
    let snapshot_equity: IndexMap<Currency, Money> = snapshot
        .total_equity
        .into_iter()
        .map(|money| (money.currency, money))
        .collect();

    assert!(matches!(account, AccountAny::Wallet(_)));
    assert_eq!(balances[&aud].as_decimal(), expected_aud);
    assert_eq!(balances[&usd].as_decimal(), expected_usd);
    assert_eq!(mark_values[&usd].as_decimal(), expected_mark);
    assert_eq!(equity[&aud].as_decimal(), expected_aud);
    assert_eq!(equity[&usd].as_decimal(), expected_usd);
    assert_eq!(snapshot_equity[&aud].as_decimal(), expected_aud);
    assert_eq!(snapshot_equity[&usd].as_decimal(), expected_usd);
}

#[rstest]
fn test_equity_multi_currency_cash_broker_routed_counts_credited_asset_once(
    mut simple_cache: Cache,
    clock: VirtualClock,
) {
    let account_id = AccountId::new("IB-DUN433229");
    let aud = Currency::AUD();
    let usd = Currency::USD();
    let instrument = InstrumentAny::CurrencyPair(default_fx_ccy(
        Symbol::from("AUD/USD"),
        Some(Venue::new("IBIS")),
    ));
    simple_cache.add_instrument(instrument.clone()).unwrap();

    let state = AccountState::new(
        account_id,
        AccountType::Cash,
        vec![
            AccountBalance::new(Money::new(0.0, aud), Money::zero(aud), Money::new(0.0, aud)),
            AccountBalance::new(
                Money::new(1_000.0, usd),
                Money::zero(usd),
                Money::new(1_000.0, usd),
            ),
        ],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        None,
    );

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    portfolio.update_account(&state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);

    let quote = get_quote_tick(&instrument, 100.0, 101.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-BR-CASH"),
    );
    let position = Position::new(&instrument, fill.clone());
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_order(&OrderEventAny::Filled(fill));
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let equity = portfolio.equity(&Venue::new("IBIS"), None);

    assert_eq!(equity[&aud].as_decimal(), dec!(1));
    assert_eq!(equity[&usd].as_decimal(), dec!(900));
}

#[rstest]
fn test_equity_multi_currency_cash_retains_inverse_mark(mut portfolio: Portfolio) {
    let instrument = InstrumentAny::CryptoPerpetual(btcusd_bybit());
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));

    let quote = get_quote_tick(&instrument, 10_000.0, 10_001.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("100000"),
        Price::new(10_000.0, instrument.price_precision()),
        PositionId::new("P-INVERSE-EQUITY"),
    );
    let position = Position::new(&instrument, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let venue = instrument.id().venue;
    let mark_values = portfolio.mark_values(&venue, Some(&account_id));
    let equity = portfolio.equity(&venue, Some(&account_id));

    assert_eq!(mark_values[&Currency::BTC()].as_decimal(), dec!(10));
    assert_eq!(equity[&Currency::BTC()].as_decimal(), dec!(20));
}

#[rstest]
fn test_equity_marks_inverse_zero_price_unpriced(mut portfolio: Portfolio) {
    let instrument = InstrumentAny::CryptoPerpetual(btcusd_bybit());
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));

    let quote = get_quote_tick(&instrument, 0.0, 0.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("100000"),
        Price::new(10_000.0, instrument.price_precision()),
        PositionId::new("P-INVERSE-ZERO-PRICE"),
    );
    let position = Position::new(&instrument, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let venue = instrument.id().venue;
    let mark_values = portfolio.mark_values(&venue, Some(&account_id));
    let net_exposure = portfolio.net_exposure(&instrument.id(), None, Some(&account_id), None);
    let net_exposures = portfolio.net_exposures(&venue, Some(&account_id), None);

    assert!(mark_values.is_empty());
    assert_eq!(net_exposure, None);
    assert_eq!(net_exposures, None);
    assert_eq!(
        portfolio.missing_price_instruments(&venue, None),
        vec![instrument.id()]
    );
}

#[rstest]
fn test_unfiltered_equity_does_not_skip_marks_for_non_balance_account(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let aud = Currency::AUD();
    let usd = Currency::USD();
    let account_a = AccountId::new("OTHER-001");
    let account_b = AccountId::new("SIM-002");
    let state_a = AccountState::new(
        account_a,
        AccountType::Cash,
        vec![
            AccountBalance::new(Money::new(1.0, aud), Money::zero(aud), Money::new(1.0, aud)),
            AccountBalance::new(
                Money::new(900.0, usd),
                Money::zero(usd),
                Money::new(900.0, usd),
            ),
        ],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        None,
    );
    let state_b = AccountState::new(
        account_b,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::new(500.0, usd),
            Money::zero(usd),
            Money::new(500.0, usd),
        )],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        None,
    );
    portfolio.update_account(&state_a);
    portfolio.update_account(&state_b);

    let quote = get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_a,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-OTHER-ACCOUNT-EQUITY"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let scoped = portfolio.equity(&Venue::test_default(), Some(&account_a));
    let unfiltered = portfolio.equity(&Venue::test_default(), None);

    assert_eq!(scoped[&usd].as_decimal(), dec!(900));
    assert_eq!(unfiltered[&usd].as_decimal(), dec!(600));
}

#[rstest]
fn test_unfiltered_mark_values_preserve_venue_account_conversion(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    instrument_gbpusd: InstrumentAny,
) {
    let account_a = AccountId::new("OTHER-001");
    let account_b = AccountId::new("SIM-002");
    let account_state = |account_id, currency| {
        AccountState::new(
            account_id,
            AccountType::Cash,
            vec![AccountBalance::new(
                Money::new(1_000.0, currency),
                Money::zero(currency),
                Money::new(1_000.0, currency),
            )],
            vec![],
            true,
            uuid4(),
            0.into(),
            0.into(),
            Some(currency),
        )
    };
    portfolio.update_account(&account_state(account_a, Currency::USD()));
    portfolio.update_account(&account_state(account_b, Currency::GBP()));

    let audusd_quote = get_quote_tick(&instrument_audusd, 100.0, 100.0, 1.0, 1.0);
    let gbpusd_quote = get_quote_tick(&instrument_gbpusd, 2.0, 2.0, 1.0, 1.0);
    {
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_quote(audusd_quote).unwrap();
        cache.add_quote(gbpusd_quote).unwrap();
    }
    portfolio.update_quote_tick(&audusd_quote);
    portfolio.update_quote_tick(&gbpusd_quote);

    for (suffix, account_id) in [("A", account_a), ("B", account_b)] {
        let fill = make_fill_for_account(
            &instrument_audusd,
            account_id,
            OrderSide::Buy,
            Quantity::from("1"),
            Price::new(100.0, instrument_audusd.price_precision()),
            PositionId::new(format!("P-GROSS-CONVERSION-{suffix}")),
        );
        let position = Position::new(&instrument_audusd, fill);
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
        portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));
    }

    let mark_values = portfolio.mark_values(&Venue::test_default(), None);

    assert_eq!(mark_values.len(), 1);
    assert_eq!(mark_values[&Currency::GBP()].as_decimal(), dec!(100));
}

#[rstest]
fn test_portfolio_valuation_uses_instrument_cost_currency(
    mut portfolio: Portfolio,
    instrument_usd_usdt_future: InstrumentAny,
) {
    let instrument = instrument_usd_usdt_future;
    let account_id = AccountId::new("SIM-001");
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));

    let mut position = open_cost_currency_position(
        &mut portfolio,
        &instrument,
        account_id,
        PositionId::new("P-USD-USDT-COST-CURRENCY"),
    );

    let venue = instrument.id().venue;
    let mark_values = portfolio.mark_values(&venue, Some(&account_id));
    let net_exposures = portfolio
        .net_exposures(&venue, Some(&account_id), None)
        .unwrap();
    let net_exposure = portfolio
        .net_exposure(&instrument.id(), None, Some(&account_id), None)
        .unwrap();
    let unrealized_pnl = portfolio
        .unrealized_pnl_for_account(&instrument.id(), None, Some(&account_id), None)
        .unwrap();

    assert!(!instrument.is_quanto());
    assert_eq!(instrument.cost_currency(), Currency::USD());
    assert_eq!(instrument.settlement_currency(), Currency::USDT());
    assert_eq!(
        mark_values,
        IndexMap::from([(Currency::USD(), Money::from("220.00 USD"))])
    );
    assert_eq!(
        net_exposures,
        IndexMap::from([(Currency::USD(), Money::from("220.00 USD"))])
    );
    assert_eq!(net_exposure, Money::from("220.00 USD"));
    assert_eq!(unrealized_pnl, Money::from("20.00 USD"));

    let closing_fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Sell,
        Quantity::from("2"),
        Price::from("120.00"),
        position.id,
    );
    position.apply(&closing_fill);
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionClosed(get_close_position(
        &position,
    )));
    let realized_pnl = portfolio
        .realized_pnl_for_account(&instrument.id(), Some(&account_id), None)
        .unwrap();

    assert_eq!(realized_pnl, Money::from("40.00 USD"));
}

#[rstest]
fn test_portfolio_valuation_converts_from_instrument_cost_currency(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_usd_usdt_future: InstrumentAny,
) {
    let instrument = instrument_usd_usdt_future;
    let account_id = AccountId::new("SIM-001");
    simple_cache.add_instrument(instrument.clone()).unwrap();
    simple_cache.set_mark_xrate(Currency::USD(), Currency::EUR(), 0.9);
    let config = PortfolioConfig::builder()
        .use_mark_xrates(true)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );
    let state = AccountState::new(
        account_id,
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::new(1_000.0, Currency::EUR()),
            Money::zero(Currency::EUR()),
            Money::new(1_000.0, Currency::EUR()),
        )],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        Some(Currency::EUR()),
    );
    portfolio.update_account(&state);

    let mut position = open_cost_currency_position(
        &mut portfolio,
        &instrument,
        account_id,
        PositionId::new("P-USD-USDT-XRATE"),
    );

    let venue = instrument.id().venue;
    let mark_values = portfolio.mark_values(&venue, Some(&account_id));
    let net_exposures = portfolio
        .net_exposures(&venue, Some(&account_id), None)
        .unwrap();
    let net_exposure = portfolio
        .net_exposure(&instrument.id(), None, Some(&account_id), None)
        .unwrap();
    let unrealized_pnl = portfolio
        .unrealized_pnl_for_account(&instrument.id(), None, Some(&account_id), None)
        .unwrap();

    assert_eq!(
        mark_values,
        IndexMap::from([(Currency::EUR(), Money::from("198.00 EUR"))])
    );
    assert_eq!(
        net_exposures,
        IndexMap::from([(Currency::EUR(), Money::from("198.00 EUR"))])
    );
    assert_eq!(net_exposure, Money::from("198.00 EUR"));
    assert_eq!(unrealized_pnl, Money::from("18.00 EUR"));

    let replacement = usd_usdt_future(Currency::USDC());
    {
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_instrument(replacement).unwrap();
        cache.set_mark_xrate(Currency::USDC(), Currency::EUR(), 1.2);
    }

    let replacement_mark_values = portfolio.mark_values(&venue, Some(&account_id));
    let replacement_net_exposures = portfolio
        .net_exposures(&venue, Some(&account_id), None)
        .unwrap();
    let replacement_net_exposure = portfolio
        .net_exposure(&instrument.id(), None, Some(&account_id), None)
        .unwrap();
    let replacement_unrealized_pnl = portfolio
        .unrealized_pnl_for_account(&instrument.id(), None, Some(&account_id), None)
        .unwrap();

    assert_eq!(
        replacement_mark_values,
        IndexMap::from([(Currency::EUR(), Money::from("198.00 EUR"))])
    );
    assert_eq!(
        replacement_net_exposures,
        IndexMap::from([(Currency::EUR(), Money::from("198.00 EUR"))])
    );
    assert_eq!(replacement_net_exposure, Money::from("198.00 EUR"));
    assert_eq!(replacement_unrealized_pnl, Money::from("18.00 EUR"));

    let closing_fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Sell,
        Quantity::from("2"),
        Price::from("120.00"),
        position.id,
    );
    position.apply(&closing_fill);
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionClosed(get_close_position(
        &position,
    )));
    let realized_pnl = portfolio
        .realized_pnl_for_account(&instrument.id(), Some(&account_id), None)
        .unwrap();

    assert_eq!(realized_pnl, Money::from("36.00 EUR"));
}

fn open_cost_currency_position(
    portfolio: &mut Portfolio,
    instrument: &InstrumentAny,
    account_id: AccountId,
    position_id: PositionId,
) -> Position {
    let quote = get_quote_tick(instrument, 110.0, 111.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);
    let fill = make_fill_for_account(
        instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("2"),
        Price::from("100.00"),
        position_id,
    );
    let position = Position::new(instrument, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));
    position
}

#[rstest]
fn test_build_snapshot_produces_equity_and_balances(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let state = get_cash_account(Some("SIM-001"));
    portfolio.update_account(&state);

    // `get_quote_tick` / `make_fill_for_account` here ignore the instrument precision
    // and use 0 decimals, so choose integer-clean inputs.
    let last = get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(last).unwrap();
    portfolio.update_quote_tick(&last);

    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-SNAP1"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    let opened = get_open_position(&position);
    portfolio.update_position(&PositionEvent::PositionOpened(opened));

    let account_id = AccountId::new("SIM-001");
    let recorded_snapshot_count = portfolio.snapshots(&account_id).len();
    let snapshot = portfolio
        .build_snapshot(&account_id)
        .expect("snapshot built");
    assert_eq!(
        portfolio.snapshots(&account_id).len(),
        recorded_snapshot_count,
        "build_snapshot must not record its returned snapshot",
    );
    assert_eq!(snapshot.account_id, AccountId::new("SIM-001"));
    assert_eq!(snapshot.account_type, AccountType::Cash);
    assert!(snapshot.margins.is_empty(), "cash account has no margins");

    // balance.total (10.00 USD) + mark_value (1 * 100 = 100.00 USD) = 110.00 USD
    let usd_equity = snapshot
        .total_equity
        .iter()
        .find(|m| m.currency == Currency::USD())
        .expect("USD total_equity");
    assert_eq!(usd_equity.as_decimal(), dec!(110.0));

    let usd_balance = snapshot
        .balances
        .iter()
        .find(|b| b.currency == Currency::USD())
        .expect("USD balance");
    assert_eq!(usd_balance.total.as_decimal(), dec!(10.0));
    assert_eq!(snapshot.base_currency_equity, None);
    assert!(!snapshot.is_stale);
    assert!(snapshot.stale_instruments.is_empty());
    assert!(snapshot.stale_currencies.is_empty());
    assert!(snapshot.unpriced_instruments.is_empty());
}

#[rstest]
fn test_build_snapshot_carries_last_valid_mark(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));

    let mark = MarkPriceUpdate::new(
        instrument_audusd.id(),
        Price::new(120.0, 0),
        0.into(),
        0.into(),
    );
    portfolio.cache().borrow_mut().add_mark_price(mark).unwrap();

    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-STALE-MARK"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let current = portfolio.build_snapshot(&account_id).unwrap();

    portfolio
        .cache()
        .borrow_mut()
        .add_mark_price(MarkPriceUpdate::new(
            instrument_audusd.id(),
            Price::zero(0),
            1.into(),
            1.into(),
        ))
        .unwrap();
    let carried = portfolio.build_snapshot(&account_id).unwrap();
    let usd_equity = |snapshot: &PortfolioSnapshot| {
        snapshot
            .total_equity
            .iter()
            .find(|money| money.currency == Currency::USD())
            .unwrap()
            .as_decimal()
    };

    assert_eq!(usd_equity(&current), dec!(130));
    assert_eq!(usd_equity(&carried), dec!(130));
    assert_eq!(current.base_currency_equity, None);
    assert!(!current.is_stale);
    assert_eq!(carried.base_currency_equity, None);
    assert!(carried.is_stale);
    assert_eq!(carried.stale_instruments, vec![instrument_audusd.id()]);
    assert!(carried.stale_currencies.is_empty());
    assert!(carried.unpriced_instruments.is_empty());

    portfolio
        .cache()
        .borrow_mut()
        .add_mark_price(MarkPriceUpdate::new(
            instrument_audusd.id(),
            Price::new(125.0, 0),
            2.into(),
            2.into(),
        ))
        .unwrap();
    let recovered = portfolio.build_snapshot(&account_id).unwrap();

    assert_eq!(usd_equity(&recovered), dec!(135));
    assert!(!recovered.is_stale);
    assert!(recovered.stale_instruments.is_empty());
}

#[rstest]
fn test_build_snapshot_keeps_stale_flag_when_opposite_side_is_current(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));
    portfolio
        .cache()
        .borrow_mut()
        .add_quote(get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0))
        .unwrap();

    for (side, position_id) in [
        (OrderSide::Sell, PositionId::new("P-STALE-ASK")),
        (OrderSide::Buy, PositionId::new("P-CURRENT-BID")),
    ] {
        let fill = make_fill_for_account(
            &instrument_audusd,
            account_id,
            side,
            Quantity::from("1"),
            Price::new(100.0, 0),
            position_id,
        );
        let position = Position::new(&instrument_audusd, fill);
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
    }
    assert!(!portfolio.build_snapshot(&account_id).unwrap().is_stale);

    portfolio
        .cache()
        .borrow_mut()
        .add_quote(get_quote_tick(&instrument_audusd, 125.0, 0.0, 1.0, 1.0))
        .unwrap();
    let carried = portfolio.build_snapshot(&account_id).unwrap();

    assert!(carried.is_stale);
    assert_eq!(carried.stale_instruments, vec![instrument_audusd.id()]);
    assert!(carried.unpriced_instruments.is_empty());

    portfolio
        .cache()
        .borrow_mut()
        .add_quote(get_quote_tick(&instrument_audusd, 126.0, 127.0, 1.0, 1.0))
        .unwrap();
    let recovered = portfolio.build_snapshot(&account_id).unwrap();

    assert!(!recovered.is_stale);
    assert!(recovered.stale_instruments.is_empty());
}

#[rstest]
fn test_build_snapshot_clears_stale_flag_after_stale_side_closes(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));
    portfolio
        .cache()
        .borrow_mut()
        .add_quote(get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0))
        .unwrap();

    let long_fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-STALE-CLOSED-BID"),
    );
    let long_position = Position::new(&instrument_audusd, long_fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&long_position, OmsType::Hedging)
        .unwrap();

    let short_fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Sell,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-CURRENT-OPEN-ASK"),
    );
    let short_position = Position::new(&instrument_audusd, short_fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&short_position, OmsType::Hedging)
        .unwrap();

    assert!(!portfolio.build_snapshot(&account_id).unwrap().is_stale);

    portfolio
        .cache()
        .borrow_mut()
        .add_quote(get_quote_tick(&instrument_audusd, 0.0, 125.0, 1.0, 1.0))
        .unwrap();
    assert!(portfolio.build_snapshot(&account_id).unwrap().is_stale);

    let closed_long = Position {
        side: PositionSide::Flat,
        ts_closed: Some(UnixNanos::from(1)),
        ..long_position
    };

    portfolio
        .cache()
        .borrow_mut()
        .update_position(&closed_long)
        .unwrap();
    let recovered = portfolio.build_snapshot(&account_id).unwrap();

    assert!(!recovered.is_stale);
    assert!(recovered.stale_instruments.is_empty());
}

#[rstest]
fn test_build_snapshot_flags_never_priced_position(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-NEVER-PRICED"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let snapshot = portfolio.build_snapshot(&account_id).unwrap();

    assert_eq!(snapshot.base_currency_equity, None);
    assert!(snapshot.is_stale);
    assert!(snapshot.stale_instruments.is_empty());
    assert!(snapshot.stale_currencies.is_empty());
    assert_eq!(snapshot.unpriced_instruments, vec![instrument_audusd.id()]);
}

#[rstest]
fn test_build_snapshot_keeps_unpriced_flag_for_credited_cash_asset(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Cash,
        vec![
            AccountBalance::new(
                Money::from("1 AUD"),
                Money::zero(Currency::AUD()),
                Money::from("1 AUD"),
            ),
            AccountBalance::new(
                Money::from("900.00 USD"),
                Money::zero(Currency::USD()),
                Money::from("900.00 USD"),
            ),
        ],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        None,
    ));
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-UNPRICED-CREDITED-ASSET"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let snapshot = portfolio.build_snapshot(&account_id).unwrap();

    assert!(snapshot.is_stale);
    assert!(snapshot.stale_instruments.is_empty());
    assert!(snapshot.stale_currencies.is_empty());
    assert_eq!(snapshot.unpriced_instruments, vec![instrument_audusd.id()]);
    assert_eq!(snapshot.total_equity.len(), 2);
    assert!(snapshot.total_equity.contains(&Money::from("1 AUD")));
    assert!(snapshot.total_equity.contains(&Money::from("900.00 USD")));
}

fn update_multi_currency_account(
    portfolio: &mut Portfolio,
    account_id: &str,
    account_type: AccountType,
    balances: &[&str],
) {
    let balances = balances
        .iter()
        .map(|total| {
            let total = Money::from(*total);
            AccountBalance::new(total, Money::zero(total.currency), total)
        })
        .collect();
    portfolio.update_account(&AccountState::new(
        AccountId::new(account_id),
        account_type,
        balances,
        vec![],
        true,
        UUID4::new(),
        0.into(),
        0.into(),
        None,
    ));
}

// Quotes are BTCUSDT 40,000 / 40,010 and ETHUSDT 2,000 / 2,001
#[rstest]
#[case::bought_with_quote_currency(&["1000 USDT"], &["600 USDT", "0.01 BTC"], Some("1000 USDT"))]
#[case::nothing_left_in_quote_currency(&["1000 USDT"], &["0 USDT", "0.025 BTC"], Some("1000 USDT"))]
#[case::sold_back(&["1000 USDT"], &["1100 USDT", "0 BTC"], Some("1100 USDT"))]
#[case::two_assets(&["1000 USDT"], &["200 USDT", "0.01 BTC", "0.2 ETH"], Some("1000 USDT"))]
#[case::funded_in_both(&["0.01 BTC", "600 USDT"], &["0.02 BTC", "210 USDT"], None)]
#[case::restarted_with_holdings(&["600 USDT", "0.01 BTC"], &["600 USDT", "0.01 BTC"], None)]
#[case::empty_funding_ignored(&["1000 USDT", "0 USD"], &["600 USDT", "0 USD", "0.01 BTC"], Some("1000 USDT"))]
#[case::single_currency(&["1000 USDT"], &["1100 USDT"], None)]
#[case::no_pair_for_asset(&["1000 USDT"], &["900 USDT", "100 USD"], None)]
#[case::funded_in_asset(&["1 BTC"], &["0.5 BTC", "20000 USDT"], None)]
fn test_build_snapshot_converts_equity_to_funding_currency(
    #[case] funding: &[&str],
    #[case] current: &[&str],
    #[case] expected: Option<&str>,
    #[values(AccountType::Cash, AccountType::Wallet)] account_type: AccountType,
    mut portfolio: Portfolio,
    currency_pair_btcusdt: CurrencyPair,
    currency_pair_ethusdt: CurrencyPair,
) {
    for (pair, bid, ask) in [
        (currency_pair_btcusdt, 40_000.0, 40_010.0),
        (currency_pair_ethusdt, 2_000.0, 2_001.0),
    ] {
        let instrument = InstrumentAny::CurrencyPair(pair);
        let quote = get_quote_tick(&instrument, bid, ask, 1.0, 1.0);
        let cache = portfolio.cache();
        cache.borrow_mut().add_instrument(instrument).unwrap();
        cache.borrow_mut().add_quote(quote).unwrap();
    }

    for balances in [funding, current] {
        update_multi_currency_account(&mut portfolio, "BINANCE-001", account_type, balances);
    }

    let snapshot = portfolio
        .build_snapshot(&AccountId::new("BINANCE-001"))
        .unwrap();

    assert_eq!(snapshot.base_currency_equity, expected.map(Money::from));
    assert_eq!(snapshot.total_equity.len(), current.len());
    assert!(!snapshot.is_stale);
}

#[rstest]
fn test_build_snapshot_funding_conversion_preserves_native_precision(
    #[values("1", "10")] multiplier: &str,
    #[values(AccountType::Cash, AccountType::Wallet)] account_type: AccountType,
    mut portfolio: Portfolio,
    mut audusd_sim: CurrencyPair,
) {
    audusd_sim.multiplier = Quantity::from(multiplier);
    let mark = MarkPriceUpdate::new(audusd_sim.id(), Price::from("0.65004"), 1.into(), 1.into());
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();
    portfolio.cache().borrow_mut().add_mark_price(mark).unwrap();
    for balances in [&["1000 USD"][..], &["935 USD", "100 AUD"]] {
        update_multi_currency_account(&mut portfolio, "SIM-001", account_type, balances);
    }

    let snapshot = portfolio
        .build_snapshot(&AccountId::new("SIM-001"))
        .unwrap();

    assert_eq!(
        snapshot.base_currency_equity,
        Some(Money::from_str_exact("1000.004 USD").unwrap()),
    );
}

#[rstest]
#[case::no_mark(None)]
#[case::undefined_mark(Some(Price::from_raw(PRICE_UNDEF, 0)))]
fn test_build_snapshot_values_borrowed_currency_at_ask(
    #[case] mark: Option<Price>,
    mut portfolio: Portfolio,
    instrument_btcusdt: InstrumentAny,
) {
    let account_id = AccountId::new("BINANCE-001");
    update_multi_currency_account(
        &mut portfolio,
        account_id.as_str(),
        AccountType::Cash,
        &["1000 USDT", "0 BTC"],
    );
    {
        let cache = portfolio.cache();
        let mut cache = cache.borrow_mut();
        let quote = get_quote_tick(&instrument_btcusdt, 40_000.0, 40_010.0, 1.0, 1.0);
        cache.add_quote(quote).unwrap();

        if let Some(price) = mark {
            let update = MarkPriceUpdate::new(instrument_btcusdt.id(), price, 1.into(), 1.into());
            cache.add_mark_price(update).unwrap();
        }

        let mut account = cache.account_mut(&account_id).unwrap();
        let AccountAny::Cash(cash) = &mut *account else {
            panic!("Expected CashAccount")
        };
        cash.allow_borrowing = true;
    }
    update_multi_currency_account(
        &mut portfolio,
        account_id.as_str(),
        AccountType::Cash,
        &["1400 USDT", "-0.01 BTC"],
    );

    let snapshot = portfolio.build_snapshot(&account_id).unwrap();

    assert_eq!(
        snapshot.base_currency_equity,
        Some(Money::from("999.90 USDT"))
    );
    assert!(!snapshot.is_stale);
    assert!(snapshot.unpriced_instruments.is_empty());
}

#[rstest]
fn test_build_snapshot_flags_unpriced_and_stale_funding_conversion(
    mut portfolio: Portfolio,
    instrument_btcusdt: InstrumentAny,
) {
    let account_id = AccountId::new("BINANCE-001");
    let instrument_id = instrument_btcusdt.id();
    let set_mark = |portfolio: &Portfolio, price: &str, ts: u64| {
        let mark = MarkPriceUpdate::new(instrument_id, Price::from(price), ts.into(), ts.into());
        portfolio.cache().borrow_mut().add_mark_price(mark).unwrap();
    };

    for balances in [&["1000 USDT"][..], &["600 USDT", "0.01 BTC"]] {
        update_multi_currency_account(&mut portfolio, "BINANCE-001", AccountType::Cash, balances);
    }

    let unpriced = portfolio.build_snapshot(&account_id).unwrap();
    set_mark(&portfolio, "40000.00", 1);
    let current = portfolio.build_snapshot(&account_id).unwrap();
    set_mark(&portfolio, "0.00", 2);
    let carried = portfolio.build_snapshot(&account_id).unwrap();

    assert_eq!(unpriced.base_currency_equity, None);
    assert_eq!(unpriced.unpriced_instruments, vec![instrument_id]);
    assert!(unpriced.is_stale);
    assert_eq!(current.base_currency_equity, Some(Money::from("1000 USDT")));
    assert!(!current.is_stale);
    assert_eq!(carried.base_currency_equity, Some(Money::from("1000 USDT")));
    assert_eq!(carried.stale_instruments, vec![instrument_id]);
    assert!(carried.unpriced_instruments.is_empty());
}

#[rstest]
#[case("BINANCE-001", "1000 USDT")]
#[case("KRAKEN-001", "1100 USDT")]
fn test_build_snapshot_prefers_account_venue_for_funding_conversion(
    #[case] account_id: &str,
    #[case] expected: &str,
    mut portfolio: Portfolio,
    currency_pair_btcusdt: CurrencyPair,
) {
    let mut other_venue = currency_pair_btcusdt.clone();
    other_venue.id = InstrumentId::from("BTCUSDT.KRAKEN");
    let other_venue = InstrumentAny::CurrencyPair(other_venue);
    let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt);
    {
        let cache = portfolio.cache();
        let mut cache = cache.borrow_mut();
        cache.add_instrument(other_venue.clone()).unwrap();
        cache
            .add_quote(get_quote_tick(&instrument, 40_000.0, 40_010.0, 1.0, 1.0))
            .unwrap();
        cache
            .add_quote(get_quote_tick(&other_venue, 50_000.0, 50_010.0, 1.0, 1.0))
            .unwrap();
    }

    for balances in [&["1000 USDT"][..], &["600 USDT", "0.01 BTC"]] {
        update_multi_currency_account(&mut portfolio, account_id, AccountType::Cash, balances);
    }

    let snapshot = portfolio
        .build_snapshot(&AccountId::new(account_id))
        .unwrap();

    assert_eq!(snapshot.base_currency_equity, Some(Money::from(expected)));
}

#[rstest]
#[case::fallback_other_venue("BTCUSDT.KRAKEN", false, true, Some("1100 USDT"))]
#[case::fallback_same_venue("BTCUSDT-POOL2.BINANCE", false, true, Some("1100 USDT"))]
#[case::both_priced_other_venue("BTCUSDT.KRAKEN", true, true, Some("1000 USDT"))]
#[case::both_priced_same_venue("BTCUSDT-POOL2.BINANCE", true, true, Some("1000 USDT"))]
#[case::preferred_only("BTCUSDT.KRAKEN", true, false, Some("1000 USDT"))]
#[case::neither_priced("BTCUSDT-POOL2.BINANCE", false, false, None)]
fn test_build_snapshot_tries_priced_funding_pairs_in_preference_order(
    #[case] fallback_id: &str,
    #[case] preferred_priced: bool,
    #[case] fallback_priced: bool,
    #[case] expected: Option<&str>,
    #[values(AccountType::Cash, AccountType::Wallet)] account_type: AccountType,
    mut portfolio: Portfolio,
    currency_pair_btcusdt: CurrencyPair,
) {
    let mut fallback = currency_pair_btcusdt.clone();
    fallback.id = InstrumentId::from(fallback_id);
    let preferred = InstrumentAny::CurrencyPair(currency_pair_btcusdt);
    let fallback = InstrumentAny::CurrencyPair(fallback);
    {
        let cache = portfolio.cache();
        let mut cache = cache.borrow_mut();
        for (instrument, priced, bid) in [
            (&fallback, fallback_priced, 50_000.0),
            (&preferred, preferred_priced, 40_000.0),
        ] {
            cache.add_instrument(instrument.clone()).unwrap();
            if priced {
                cache
                    .add_quote(get_quote_tick(instrument, bid, bid + 10.0, 1.0, 1.0))
                    .unwrap();
            }
        }
    }

    for balances in [&["1000 USDT"][..], &["600 USDT", "0.01 BTC"]] {
        update_multi_currency_account(&mut portfolio, "BINANCE-001", account_type, balances);
    }

    let snapshot = portfolio
        .build_snapshot(&AccountId::new("BINANCE-001"))
        .unwrap();

    assert_eq!(snapshot.base_currency_equity, expected.map(Money::from));
    assert!(snapshot.stale_instruments.is_empty());
    assert_eq!(snapshot.is_stale, expected.is_none());
    if expected.is_some() {
        assert!(snapshot.unpriced_instruments.is_empty());
    } else {
        assert_eq!(snapshot.unpriced_instruments, vec![preferred.id()]);
    }
}

#[rstest]
#[case(&["1000 USDT", "0.01 BTC", "5 USD"])]
#[case(&["1000 USDT", "5 USD", "0.01 BTC"])]
fn test_build_snapshot_funding_conversion_flags_ignore_balance_order(
    #[case] balances: &[&str],
    mut portfolio: Portfolio,
) {
    // BTCUSDT has no price, and there is no pair for USD
    for balances in [&["1000 USDT"][..], balances] {
        update_multi_currency_account(&mut portfolio, "BINANCE-001", AccountType::Cash, balances);
    }

    let snapshot = portfolio
        .build_snapshot(&AccountId::new("BINANCE-001"))
        .unwrap();

    assert_eq!(snapshot.base_currency_equity, None);
    assert!(snapshot.unpriced_instruments.is_empty());
    assert!(!snapshot.is_stale);
}

// Reported margin equity holds a bought coin in both its balance and unrealized PnL, so a
// converted total would count the gain twice
#[rstest]
fn test_build_snapshot_skips_funding_conversion_for_margin_account(
    mut portfolio: Portfolio,
    instrument_btcusdt: InstrumentAny,
) {
    let quote = get_quote_tick(&instrument_btcusdt, 40_000.0, 40_010.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    for balances in [&["1000 USDT"][..], &["600 USDT", "0.01 BTC"]] {
        update_multi_currency_account(&mut portfolio, "BINANCE-001", AccountType::Margin, balances);
    }

    let snapshot = portfolio
        .build_snapshot(&AccountId::new("BINANCE-001"))
        .unwrap();

    assert_eq!(snapshot.base_currency_equity, None);
    assert_eq!(snapshot.total_equity.len(), 2);
}

#[rstest]
fn test_build_snapshot_carries_last_valid_xrate(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    simple_cache.set_mark_xrate(Currency::USD(), Currency::EUR(), 0.9);
    simple_cache
        .add_mark_price(MarkPriceUpdate::new(
            instrument_audusd.id(),
            Price::new(100.0, 0),
            0.into(),
            0.into(),
        ))
        .unwrap();
    let config = PortfolioConfig::builder()
        .use_mark_xrates(true)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from("1000.00 EUR"),
            Money::zero(Currency::EUR()),
            Money::from("1000.00 EUR"),
        )],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        Some(Currency::EUR()),
    ));
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-STALE-XRATE"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let current = portfolio.build_snapshot(&account_id).unwrap();
    portfolio.cache().borrow_mut().clear_mark_xrates();
    let carried = portfolio.build_snapshot(&account_id).unwrap();

    assert_eq!(
        current.base_currency_equity,
        Some(Money::from("1090.00 EUR"))
    );
    assert!(!current.is_stale);
    assert_eq!(
        carried.base_currency_equity,
        Some(Money::from("1090.00 EUR"))
    );
    assert!(carried.is_stale);
    assert!(carried.stale_instruments.is_empty());
    assert_eq!(carried.stale_currencies, vec![Currency::USD()]);
    assert!(carried.unpriced_instruments.is_empty());

    portfolio
        .cache()
        .borrow_mut()
        .set_mark_xrate(Currency::USD(), Currency::EUR(), 0.8);
    let recovered = portfolio.build_snapshot(&account_id).unwrap();

    assert_eq!(
        recovered.base_currency_equity,
        Some(Money::from("1080.00 EUR"))
    );
    assert!(!recovered.is_stale);
    assert!(recovered.stale_currencies.is_empty());
}

#[rstest]
fn test_snapshot_timer_not_armed_without_config(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    // Portfolio fixture uses default config with snapshot_interval_ms = None
    let state = get_cash_account(Some("SIM-001"));
    portfolio.update_account(&state);

    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(0.8, instrument_audusd.price_precision()),
        PositionId::new("P-TIMER1"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let names: Vec<String> = portfolio
        .clock()
        .borrow()
        .timer_names()
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    assert!(
        !names.iter().any(|n| n.starts_with("portfolio_snapshot.")),
        "no snapshot timer should be armed when interval is unset"
    );
}

#[rstest]
fn test_default_equity_curve_samples_daily_while_flat(simple_cache: Cache, clock: VirtualClock) {
    use nautilus_common::timer::TimeEventCallback;
    use nautilus_core::datetime::NANOSECONDS_IN_DAY;

    let test_clock = Rc::new(RefCell::new(clock));
    let clock = Rc::clone(&test_clock) as Rc<RefCell<dyn Clock>>;
    let mut portfolio = Portfolio::new(clock, Rc::new(RefCell::new(simple_cache)), None);
    let account_id = AccountId::new("SIM-001");

    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));

    let timer_name = format!("portfolio_equity_curve.{account_id}");
    assert_eq!(portfolio.snapshots(&account_id).len(), 1);
    assert_eq!(
        portfolio.clock().borrow().next_time_ns(&timer_name),
        Some(UnixNanos::from(NANOSECONDS_IN_DAY)),
    );

    let events = test_clock
        .borrow_mut()
        .advance_time(UnixNanos::from(NANOSECONDS_IN_DAY), true);
    let handlers = test_clock.borrow().match_handlers(events);
    assert_eq!(handlers.len(), 1);
    for handler in handlers {
        match handler.callback {
            TimeEventCallback::RustLocal(callback) => callback(handler.event),
            _ => panic!("expected RustLocal callback"),
        }
    }

    let snapshots = portfolio.snapshots(&account_id);
    assert_eq!(snapshots.len(), 2);
    assert!(snapshots[0].is_registration);
    assert!(!snapshots[1].is_registration);
    assert_eq!(snapshots[1].ts_event, UnixNanos::from(NANOSECONDS_IN_DAY));
    assert!(
        portfolio
            .cache()
            .borrow()
            .positions_open(None, None, None, Some(&account_id), None)
            .is_empty(),
    );
}

#[rstest]
fn test_portfolio_statistics_use_daily_equity_curve(simple_cache: Cache, clock: VirtualClock) {
    use nautilus_common::timer::TimeEventCallback;
    use nautilus_core::datetime::NANOSECONDS_IN_DAY;

    let mut clock = clock;
    let start_ns = NANOSECONDS_IN_DAY + NANOSECONDS_IN_DAY / 2;
    let _ = clock.advance_time(UnixNanos::from(start_ns), true);
    let test_clock = Rc::new(RefCell::new(clock));
    let clock = Rc::clone(&test_clock) as Rc<RefCell<dyn Clock>>;
    let mut portfolio = Portfolio::new(clock, Rc::new(RefCell::new(simple_cache)), None);
    let account_id = AccountId::new("SIM-001");
    let account_state = |total: &str, ts_event: u64| {
        AccountState::new(
            account_id,
            AccountType::Cash,
            vec![AccountBalance::new(
                Money::from(total),
                Money::zero(Currency::USD()),
                Money::from(total),
            )],
            vec![],
            true,
            UUID4::new(),
            UnixNanos::from(ts_event),
            UnixNanos::from(ts_event),
            Some(Currency::USD()),
        )
    };

    portfolio.update_account(&account_state("100.00 USD", start_ns));
    portfolio.update_account(&account_state("120.00 USD", 2 * NANOSECONDS_IN_DAY));

    let events = test_clock
        .borrow_mut()
        .advance_time(UnixNanos::from(2 * NANOSECONDS_IN_DAY), true);
    let handlers = test_clock.borrow().match_handlers(events);
    for handler in handlers {
        match handler.callback {
            TimeEventCallback::RustLocal(callback) => callback(handler.event),
            _ => panic!("expected RustLocal callback"),
        }
    }
    portfolio.update_account(&account_state("132.00 USD", 3 * NANOSECONDS_IN_DAY));
    let events = test_clock
        .borrow_mut()
        .advance_time(UnixNanos::from(3 * NANOSECONDS_IN_DAY), true);
    let handlers = test_clock.borrow().match_handlers(events);
    for handler in handlers {
        match handler.callback {
            TimeEventCallback::RustLocal(callback) => callback(handler.event),
            _ => panic!("expected RustLocal callback"),
        }
    }

    let statistics = portfolio.statistics();

    assert_eq!(portfolio.snapshots(&account_id).len(), 3);
    assert!(approx_eq!(
        f64,
        statistics.returns["Average (Return)"],
        0.15,
        epsilon = 1e-12
    ));
}

#[rstest]
fn test_equity_curve_can_be_disabled(simple_cache: Cache, clock: VirtualClock) {
    let config = PortfolioConfig::builder()
        .equity_curve(false)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );
    let account_id = AccountId::new("SIM-001");

    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));

    assert!(portfolio.snapshots(&account_id).is_empty());
    assert!(
        !portfolio
            .clock()
            .borrow()
            .timer_names()
            .contains(&format!("portfolio_equity_curve.{account_id}").as_str()),
    );
}

#[rstest]
fn test_intraday_snapshot_timer_does_not_create_daily_returns(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let test_clock = Rc::new(RefCell::new(clock));
    let start = UnixNanos::from(NANOSECONDS_IN_DAY + NANOSECONDS_IN_DAY / 2);
    let _ = test_clock.borrow_mut().advance_time(start, true);
    let config = PortfolioConfig::builder()
        .equity_curve(false)
        .snapshot_interval_ms(1_000)
        .build()
        .unwrap();

    let mut portfolio = Portfolio::new(
        Rc::clone(&test_clock) as Rc<RefCell<dyn Clock>>,
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );

    let account_id = AccountId::new("SIM-001");
    let cash = Money::from("100.00 USD");
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            cash,
            Money::zero(Currency::USD()),
            cash,
        )],
        vec![],
        true,
        UUID4::new(),
        start,
        start,
        Some(Currency::USD()),
    ));
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("100"),
        PositionId::new("P-INTRADAY"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    for (seconds, bid, ask) in [(1, "100", "101"), (2, "110", "111")] {
        let ts = start + DurationNanos::from_secs(seconds);

        let quote = QuoteTick::new(
            instrument_audusd.id(),
            Price::from(bid),
            Price::from(ask),
            Quantity::from("1"),
            Quantity::from("1"),
            ts,
            ts,
        );

        portfolio.cache().borrow_mut().add_quote(quote).unwrap();
        portfolio.update_quote_tick(&quote);
        let events = test_clock.borrow_mut().advance_time(ts, true);
        let handlers = test_clock.borrow().match_handlers(events);
        assert_eq!(handlers.len(), 1);

        for handler in handlers {
            match handler.callback {
                TimeEventCallback::RustLocal(callback) => callback(handler.event),
                _ => panic!("expected RustLocal callback"),
            }
        }
    }

    let snapshots = portfolio.snapshots(&account_id);
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0].ts_event, start + DurationNanos::from_secs(1));
    assert_eq!(snapshots[1].ts_event, start + DurationNanos::from_secs(2));
    assert_eq!(snapshots[0].total_equity, vec![Money::from("200.00 USD")]);
    assert_eq!(snapshots[1].total_equity, vec![Money::from("210.00 USD")]);
    assert!(!snapshots[0].is_registration);
    assert!(!snapshots[1].is_registration);
    assert!(
        snapshots
            .iter()
            .all(|snapshot| snapshot.unpriced_instruments.is_empty()),
    );
    assert!(portfolio.analyzer().portfolio_returns().is_empty());
}

#[rstest]
fn test_finalize_equity_curve_samples_once_and_cancels_timer(
    simple_cache: Cache,
    clock: VirtualClock,
) {
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    let account_id = AccountId::new("SIM-001");
    let timer_name = format!("portfolio_equity_curve.{account_id}");
    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));

    portfolio.finalize_equity_curve();
    portfolio.finalize_equity_curve();
    let late_account_id = AccountId::new("SIM-002");
    portfolio.update_account(&get_cash_account(Some(late_account_id.as_str())));
    portfolio.finalize_equity_curve();

    let snapshots = portfolio.snapshots(&account_id);
    assert_eq!(snapshots.len(), 2);
    assert!(snapshots[0].is_registration);
    assert!(!snapshots[1].is_registration);
    assert!(portfolio.snapshots(&late_account_id).is_empty());
    assert!(
        !portfolio
            .clock()
            .borrow()
            .timer_names()
            .contains(&timer_name.as_str())
    );
}

#[rstest]
fn test_snapshot_timer_arms_and_disarms_on_position_lifecycle(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();

    let config = PortfolioConfig::builder()
        .snapshot_interval_ms(1_000)
        .build()
        .unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );

    let state = get_cash_account(Some("SIM-001"));
    portfolio.update_account(&state);

    let last = get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(last).unwrap();
    portfolio.update_quote_tick(&last);

    // Open a position: timer should arm
    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-LC1"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let expected_name = format!("portfolio_snapshot.{}", AccountId::new("SIM-001"));
    let names_after_open: Vec<String> = portfolio
        .clock()
        .borrow()
        .timer_names()
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    assert!(
        names_after_open.contains(&expected_name),
        "snapshot timer should be armed after first position opens; had {names_after_open:?}"
    );

    // Close the position: cache must reflect flat state first, then disarm on event
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&Position {
            side: PositionSide::Flat,
            ..position.clone()
        })
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionClosed(get_closed_position(
        &position,
    )));

    let names_after_close: Vec<String> = portfolio
        .clock()
        .borrow()
        .timer_names()
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    assert!(
        !names_after_close.contains(&expected_name),
        "snapshot timer should be cancelled when venue flattens; had {names_after_close:?}"
    );
    assert!(
        portfolio
            .missing_price_instruments(&Venue::test_default(), None)
            .is_empty(),
        "unpriced-instrument tracking should be cleared when venue flattens"
    );
}

#[rstest]
fn test_equity_margin_uses_current_exchange_rate(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    instrument_gbpusd: InstrumentAny,
) {
    let account_id = AccountId::from("SIM-001");
    let gbp = Currency::GBP();
    let balance = Money::from("1000.00 GBP");
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Margin,
        vec![AccountBalance::new(balance, Money::zero(gbp), balance)],
        vec![],
        true,
        UUID4::new(),
        0.into(),
        0.into(),
        Some(gbp),
    ));

    for (instrument, bid, ask) in [
        (&instrument_audusd, "2.00000", "3.00000"),
        (&instrument_gbpusd, "1.00000", "1.00000"),
    ] {
        let quote = QuoteTick::new(
            instrument.id(),
            Price::from(bid),
            Price::from(ask),
            Quantity::from("1"),
            Quantity::from("1"),
            0.into(),
            0.into(),
        );

        portfolio.cache().borrow_mut().add_quote(quote).unwrap();
        portfolio.update_quote_tick(&quote);
    }

    for (id, side, quantity, entry) in [
        ("P-A", OrderSide::Buy, "100", "1.00000"),
        ("P-B", OrderSide::Buy, "10", "1.20000"),
        ("P-C", OrderSide::Sell, "40", "4.00000"),
    ] {
        let fill = make_fill_for_account(
            &instrument_audusd,
            account_id,
            side,
            Quantity::from(quantity),
            Price::from(entry),
            PositionId::from(id),
        );
        let position = Position::new(&instrument_audusd, fill);
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
    }

    assert_eq!(
        portfolio.unrealized_pnl(&instrument_audusd.id()),
        Some(Money::from("148.00 GBP")),
    );

    let quote = get_quote_tick(&instrument_gbpusd, 2.0, 2.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let expected = IndexMap::from([(gbp, Money::from("1074.00 GBP"))]);
    assert_eq!(portfolio.equity(&Venue::from("SIM"), None), expected);
    assert_eq!(
        portfolio.equity(&Venue::from("SIM"), Some(&account_id)),
        expected,
    );

    let quote = QuoteTick::new(
        instrument_audusd.id(),
        Price::from("2.50000"),
        Price::from("4.50000"),
        Quantity::from("1"),
        Quantity::from("1"),
        0.into(),
        0.into(),
    );

    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let expected = IndexMap::from([(gbp, Money::from("1071.50 GBP"))]);
    assert_eq!(portfolio.equity(&Venue::from("SIM"), None), expected);
    assert_eq!(
        portfolio.equity(&Venue::from("SIM"), Some(&account_id)),
        expected,
    );
}

#[rstest]
fn test_equity_margin_account_with_unrealized_pnl(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let state = get_margin_account(Some("SIM-001"));
    portfolio.update_account(&state);

    // Quote 100/101 (bid/ask), entry at 90, long unrealized = 1 * (100 - 90) = 10 USD
    let last = get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(last).unwrap();
    portfolio.update_quote_tick(&last);

    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(90.0, 0),
        PositionId::new("P-MEQ1"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let unrealized = portfolio
        .unrealized_pnls(&Venue::test_default(), None, None)
        .unwrap();
    assert_eq!(
        unrealized.get(&Currency::USD()).unwrap().as_decimal(),
        dec!(10.0)
    );

    // margin account equity = balance.total + unrealized_pnl = 10 + 10 = 20 USD
    let equity = portfolio.equity(&Venue::test_default(), None);
    assert_eq!(
        equity.get(&Currency::USD()).unwrap().as_decimal(),
        dec!(20.0)
    );
}

#[rstest]
fn test_equity_margin_account_marks_inverse_zero_price_unpriced(mut portfolio: Portfolio) {
    let instrument = InstrumentAny::CryptoPerpetual(btcusd_bybit());
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    let account_id = AccountId::new("BYBIT-001");
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));

    let quote = get_quote_tick(&instrument, 0.0, 0.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("100000"),
        Price::new(10_000.0, instrument.price_precision()),
        PositionId::new("P-INV-MARGIN-ZERO"),
    );
    let position = Position::new(&instrument, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let venue = instrument.id().venue;
    let unrealized = portfolio.unrealized_pnl(&instrument.id());
    let equity = portfolio.equity(&venue, Some(&account_id));

    assert_eq!(unrealized, None);
    assert_eq!(equity[&Currency::USD()], Money::from("10 USD"));
    assert_eq!(
        portfolio.missing_price_instruments(&venue, None),
        vec![instrument.id()]
    );
}

#[rstest]
fn test_equity_returns_empty_for_unknown_venue(portfolio: Portfolio) {
    // No account is registered for the default venue, so equity is empty
    let mut portfolio = portfolio;
    let equity = portfolio.equity(&Venue::from("UNKNOWN"), None);
    assert!(equity.is_empty());
}

#[rstest]
fn test_equity_preserves_account_balance_currency_order(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    // Pin IndexMap iteration on Portfolio::equity(): the cash-account fixture
    // loads balances in BTC, USD, USDT, ETH order, so the returned currency
    // map must iterate in that order across runs even after a position adds
    // to the USD mark value.
    let state = get_cash_account(Some("SIM-001"));
    portfolio.update_account(&state);

    let last = get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(last).unwrap();
    portfolio.update_quote_tick(&last);

    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-EQO"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let equity = portfolio.equity(&Venue::test_default(), None);
    let keys: Vec<Currency> = equity.keys().copied().collect();
    assert_eq!(
        keys,
        vec![
            Currency::BTC(),
            Currency::USD(),
            Currency::USDT(),
            Currency::ETH(),
        ],
    );
}

#[rstest]
fn test_build_snapshot_reads_margins_from_cached_account_not_last_event(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    // Regression guard: build_snapshot must read MarginAccount.margins (the live cached
    // state mutated by AccountsManager::update_positions) rather than account.last_event(),
    // since the updated AccountState is not applied back onto the account's event log.
    let state = get_margin_account(Some("SIM-001"));
    portfolio.update_account(&state);

    let account_any = portfolio
        .cache()
        .borrow()
        .account_for_venue_owned(&Venue::test_default())
        .expect("margin account registered");
    let mut margin_account = match account_any {
        AccountAny::Margin(m) => m,
        _ => panic!("expected margin account"),
    };
    let expected_maint = Money::new(42.0, Currency::USD());
    margin_account.update_maintenance_margin(instrument_audusd.id(), expected_maint);
    portfolio
        .cache()
        .borrow_mut()
        .update_account(&AccountAny::Margin(margin_account))
        .unwrap();

    let snapshot = portfolio
        .build_snapshot(&AccountId::new("SIM-001"))
        .expect("snapshot built");
    assert_eq!(snapshot.account_type, AccountType::Margin);

    let margin = snapshot
        .margins
        .iter()
        .find(|m| m.instrument_id == Some(instrument_audusd.id()))
        .expect("instrument margin present in snapshot");
    assert_eq!(margin.maintenance.as_decimal(), dec!(42.0));
}

#[rstest]
fn test_missing_price_tracked_for_unpriced_open_position(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let state = get_cash_account(Some("SIM-001"));
    portfolio.update_account(&state);

    // No quote/trade/bar provided: the position is open but unpriceable
    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-UP1"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    // Nothing contributes to mark values without a price source
    let mark_values = portfolio.mark_values(&Venue::test_default(), None);
    assert!(mark_values.is_empty());

    let tracked = portfolio.missing_price_instruments(&Venue::test_default(), None);
    assert_eq!(tracked, vec![instrument_audusd.id()]);
}

#[rstest]
fn test_missing_price_tracked_for_unpriced_margin_position(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    // Add a margin position directly to the cache without firing a PositionEvent,
    // so the portfolio's unrealized_pnls cache stays empty. With no quote/trade/bar
    // either, equity() must fail to price the position and surface it via the
    // missing-price tracker, mirroring the cash/betting path.
    let account_id = AccountId::new("SIM-001");
    let state = get_margin_account(Some(account_id.as_str()));
    portfolio.update_account(&state);

    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-MUP1"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let snapshot = portfolio.build_snapshot(&account_id).unwrap();

    assert_eq!(
        portfolio.missing_price_instruments(&Venue::test_default(), None),
        vec![instrument_audusd.id()],
        "margin snapshot path must track unpriced open positions"
    );
    assert!(snapshot.is_stale);
    assert!(snapshot.stale_instruments.is_empty());
    assert!(snapshot.stale_currencies.is_empty());
    assert_eq!(snapshot.unpriced_instruments, vec![instrument_audusd.id()]);
}

#[rstest]
fn test_missing_price_tracked_for_unpriced_cash_snapshot(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));

    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-CUP1"),
    );
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&Position::new(&instrument_audusd, fill), OmsType::Hedging)
        .unwrap();

    let snapshot = portfolio.build_snapshot(&account_id).unwrap();

    assert_eq!(snapshot.unpriced_instruments, vec![instrument_audusd.id()]);
    assert_eq!(
        portfolio.missing_price_instruments(&Venue::test_default(), Some(&account_id)),
        vec![instrument_audusd.id()],
        "cash snapshot path must track unpriced open positions"
    );
}

// Positions restored before the first account state (for example from a database
// cache) are unpriced when the equity curve takes its registration snapshot
#[rstest]
#[case::margin(get_margin_account(Some("SIM-001")))]
#[case::cash(get_cash_account(Some("SIM-001")))]
fn test_equity_curve_snapshot_does_not_latch_missing_prices(
    #[case] state: AccountState,
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    instrument_gbpusd: InstrumentAny,
) {
    let account_id = state.account_id;
    let venue = Venue::test_default();

    for (instrument, position_id) in [
        (&instrument_audusd, PositionId::new("P-RESTORED-1")),
        (&instrument_gbpusd, PositionId::new("P-RESTORED-2")),
    ] {
        let fill = make_fill_for_account(
            instrument,
            account_id,
            OrderSide::Buy,
            Quantity::from("1"),
            Price::new(100.0, 0),
            position_id,
        );
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&Position::new(instrument, fill), OmsType::Hedging)
            .unwrap();
    }

    portfolio.update_account(&state);

    let snapshots = portfolio.snapshots(&account_id);
    assert_eq!(snapshots.len(), 1);
    assert!(snapshots[0].is_stale);
    assert_eq!(
        snapshots[0].unpriced_instruments,
        vec![instrument_audusd.id(), instrument_gbpusd.id()],
    );
    assert!(portfolio.missing_price_instruments(&venue, None).is_empty());

    for instrument in [&instrument_audusd, &instrument_gbpusd] {
        let quote = get_quote_tick(instrument, 100.0, 101.0, 1.0, 1.0);
        portfolio.cache().borrow_mut().add_quote(quote).unwrap();
        portfolio.update_quote_tick(&quote);
    }

    assert!(portfolio.unrealized_pnls(&venue, None, None).is_some());
    assert!(portfolio.missing_price_instruments(&venue, None).is_empty());
    assert!(
        portfolio
            .missing_price_instruments(&venue, Some(&account_id))
            .is_empty()
    );
}

#[rstest]
fn test_margin_snapshot_keeps_priced_pnl_when_another_instrument_is_unpriced(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    instrument_gbpusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));

    let quote = get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    for (instrument, entry, position_id) in [
        (
            &instrument_audusd,
            Price::new(90.0, 0),
            PositionId::new("P-SNAPSHOT-PRICED"),
        ),
        (
            &instrument_gbpusd,
            Price::new(1.0, 0),
            PositionId::new("P-SNAPSHOT-UNPRICED"),
        ),
    ] {
        let fill = make_fill_for_account(
            instrument,
            account_id,
            OrderSide::Buy,
            Quantity::from("1"),
            entry,
            position_id,
        );
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&Position::new(instrument, fill), OmsType::Hedging)
            .unwrap();
    }

    let snapshot = portfolio.build_snapshot(&account_id).unwrap();

    assert_eq!(snapshot.unrealized_pnls, vec![Money::from("10.00 USD")]);
    assert_eq!(
        snapshot.total_equity,
        vec![
            Money::from("10.00000000 BTC"),
            Money::from("20.00000000 ETH"),
            Money::from("100000.00000000 USDT"),
            Money::from("20.00 USD"),
            Money::from("10.00 GBP"),
        ],
    );
    assert_eq!(snapshot.base_currency_equity, None);
    assert_eq!(snapshot.unpriced_instruments, vec![instrument_gbpusd.id()]);
    assert!(snapshot.is_stale);
    assert_eq!(
        portfolio.unrealized_pnls(&Venue::test_default(), Some(&account_id), None,),
        None,
        "the public collection remains fail closed",
    );
}

#[rstest]
fn test_snapshot_and_equity_reject_aggregate_value_overflow(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    instrument_gbpusd: InstrumentAny,
    #[values(AccountType::Cash, AccountType::Margin)] account_type: AccountType,
    #[values(false, true)] account_scoped: bool,
) {
    let account_id = AccountId::from("SIM-001");
    let usd = Currency::USD();
    let balance = Money::from("1.00 USD");
    let balance_eur = Money::from("3.00 EUR");
    portfolio.update_account(&AccountState::new(
        account_id,
        account_type,
        vec![
            AccountBalance::new(balance, Money::zero(usd), balance),
            AccountBalance::new(balance_eur, Money::zero(balance_eur.currency), balance_eur),
        ],
        vec![],
        true,
        UUID4::new(),
        0.into(),
        0.into(),
        None,
    ));
    let quantity = Quantity::from("100");
    let notional = Money::from_raw(MONEY_RAW_MAX / 4 * 3, usd).as_decimal();
    let price = Price::from_decimal_dp((notional / quantity.as_decimal()).trunc(), 0).unwrap();

    for instrument in [&instrument_audusd, &instrument_gbpusd] {
        let quote = QuoteTick::new(
            instrument.id(),
            price,
            price,
            quantity,
            quantity,
            0.into(),
            0.into(),
        );

        portfolio.cache().borrow_mut().add_quote(quote).unwrap();
        portfolio.update_quote_tick(&quote);

        let entry = if account_type == AccountType::Cash {
            price
        } else {
            Price::from("1.00000")
        };

        let fill = make_fill_for_account(
            instrument,
            account_id,
            OrderSide::Buy,
            quantity,
            entry,
            PositionId::new(format!("P-{}", instrument.id())),
        );
        let position = Position::new(instrument, fill);
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
    }

    let account_id_filter = account_scoped.then_some(account_id);
    assert_eq!(portfolio.build_snapshot(&account_id), None);
    assert_eq!(
        portfolio.mark_values(&Venue::from("SIM"), account_id_filter.as_ref()),
        IndexMap::new(),
    );
    assert_eq!(
        portfolio.equity(&Venue::from("SIM"), account_id_filter.as_ref()),
        IndexMap::new(),
    );
}

#[rstest]
fn test_margin_snapshot_does_not_mask_overflow_as_an_unpriced_instrument(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
    instrument_gbpusd: InstrumentAny,
) {
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    simple_cache
        .add_instrument(instrument_gbpusd.clone())
        .unwrap();
    simple_cache.set_mark_xrate(Currency::USD(), Currency::EUR(), 1e20);
    let config = PortfolioConfig::builder()
        .use_mark_xrates(true)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );
    let account_id = AccountId::new("SIM-001");
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::from("100000.00 EUR"),
            Money::zero(Currency::EUR()),
            Money::from("100000.00 EUR"),
        )],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        Some(Currency::EUR()),
    ));

    let quote = get_quote_tick(&instrument_audusd, 2.0, 2.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    for (instrument, position_id) in [
        (
            &instrument_gbpusd,
            PositionId::new("P-MISS-BEFORE-OVERFLOW"),
        ),
        (&instrument_audusd, PositionId::new("P-OVERFLOW-AFTER-MISS")),
    ] {
        let fill = make_fill_for_account(
            instrument,
            account_id,
            OrderSide::Buy,
            Quantity::from("1"),
            Price::new(1.0, 0),
            position_id,
        );
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&Position::new(instrument, fill), OmsType::Hedging)
            .unwrap();
    }

    assert_eq!(portfolio.build_snapshot(&account_id), None);
}

#[rstest]
fn test_account_scoped_query_preserves_other_account_missing_price(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    instrument_gbpusd: InstrumentAny,
) {
    let account_a = AccountId::new("SIM-001");
    let account_b = AccountId::new("SIM-002");
    portfolio.update_account(&AccountState::new(
        account_a,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from("1000.00 EUR"),
            Money::zero(Currency::EUR()),
            Money::from("1000.00 EUR"),
        )],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        Some(Currency::EUR()),
    ));
    portfolio.update_account(&AccountState::new(
        account_b,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from("500.00 USD"),
            Money::zero(Currency::USD()),
            Money::from("500.00 USD"),
        )],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        None,
    ));
    portfolio
        .cache()
        .borrow_mut()
        .add_quote(get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0))
        .unwrap();

    let mut account_a_position = None;

    for (account_id, position_id) in [
        (account_a, PositionId::new("P-MISSING-XRATE")),
        (account_b, PositionId::new("P-NATIVE-CURRENCY")),
    ] {
        let fill = make_fill_for_account(
            &instrument_audusd,
            account_id,
            OrderSide::Buy,
            Quantity::from("1"),
            Price::new(100.0, 0),
            position_id,
        );
        let position = Position::new(&instrument_audusd, fill);
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();

        if account_id == account_a {
            account_a_position = Some(position);
        }
    }

    let venue = instrument_audusd.id().venue;
    assert!(portfolio.mark_values(&venue, Some(&account_a)).is_empty());
    assert_eq!(
        portfolio.missing_price_instruments(&venue, None),
        vec![instrument_audusd.id()]
    );
    assert_eq!(
        portfolio.missing_price_instruments(&venue, Some(&account_a)),
        vec![instrument_audusd.id()]
    );
    assert!(
        portfolio
            .missing_price_instruments(&venue, Some(&account_b))
            .is_empty()
    );

    assert!(!portfolio.mark_values(&venue, Some(&account_b)).is_empty());
    assert_eq!(
        portfolio.missing_price_instruments(&venue, None),
        vec![instrument_audusd.id()]
    );
    assert_eq!(
        portfolio.missing_price_instruments(&venue, Some(&account_a)),
        vec![instrument_audusd.id()]
    );
    assert!(
        portfolio
            .missing_price_instruments(&venue, Some(&account_b))
            .is_empty()
    );

    let snapshot = portfolio.build_snapshot(&account_b).unwrap();
    assert!(!snapshot.is_stale);
    assert!(snapshot.unpriced_instruments.is_empty());
    assert_eq!(
        portfolio.missing_price_instruments(&venue, None),
        vec![instrument_audusd.id()]
    );

    let fill = make_fill_for_account(
        &instrument_gbpusd,
        account_b,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-OTHER-MISSING-PRICE"),
    );
    let position = Position::new(&instrument_gbpusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    let _ = portfolio.mark_values(&venue, Some(&account_b));
    let mut expected = vec![instrument_audusd.id(), instrument_gbpusd.id()];
    expected.sort();
    assert_eq!(portfolio.missing_price_instruments(&venue, None), expected);

    let closed = Position {
        side: PositionSide::Flat,
        ts_closed: Some(UnixNanos::from(1)),
        ..account_a_position.unwrap()
    };

    portfolio
        .cache()
        .borrow_mut()
        .update_position(&closed)
        .unwrap();
    let _ = portfolio.mark_values(&venue, Some(&account_a));
    assert_eq!(
        portfolio.missing_price_instruments(&venue, None),
        vec![instrument_gbpusd.id()]
    );
}

#[rstest]
fn test_missing_price_instruments_returned_sorted(mut portfolio: Portfolio) {
    // Open three unpriced positions on the SIM venue across instruments whose
    // InstrumentIds are intentionally not registered in sorted order. The
    // public missing_price_instruments() Vec must return them sorted, and the
    // warn-log loop in update_missing_price_state iterates the same sorted
    // sequence.
    let state = get_cash_account(Some("SIM-001"));
    portfolio.update_account(&state);

    // Build three instruments on the SIM venue with a non-alphabetic insertion order.
    let venue = Venue::test_default();
    let raw_symbols = ["NZD/USD", "EUR/USD", "CHF/USD"];
    let instrument_ids: Vec<InstrumentId> = raw_symbols
        .iter()
        .map(|sym| {
            let instrument =
                InstrumentAny::CurrencyPair(default_fx_ccy(Symbol::from(*sym), Some(venue)));
            let id = instrument.id();
            portfolio
                .cache()
                .borrow_mut()
                .add_instrument(instrument.clone())
                .unwrap();

            // Open a position without a quote so the instrument flows into the
            // unpriced tracker.
            let fill = make_fill_for_account(
                &instrument,
                AccountId::new("SIM-001"),
                OrderSide::Buy,
                Quantity::from("1"),
                Price::new(100.0, 0),
                PositionId::new(format!("P-{}", sym.replace('/', ""))),
            );
            let position = Position::new(&instrument, fill);
            portfolio
                .cache()
                .borrow_mut()
                .add_position(&position, OmsType::Hedging)
                .unwrap();
            portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));
            id
        })
        .collect();

    let _ = portfolio.mark_values(&venue, None);

    let mut expected = instrument_ids;
    expected.sort();
    assert_eq!(portfolio.missing_price_instruments(&venue, None), expected);
}

#[rstest]
fn test_missing_price_cleared_when_priced_again(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let state = get_cash_account(Some("SIM-001"));
    portfolio.update_account(&state);

    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-UP2"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    // First call with no price: tracked
    let _ = portfolio.mark_values(&Venue::test_default(), None);
    assert_eq!(
        portfolio.missing_price_instruments(&Venue::test_default(), None),
        vec![instrument_audusd.id()]
    );

    // Feed a quote, recompute: tracked set cleared
    let quote = get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);
    let mark_values = portfolio.mark_values(&Venue::test_default(), None);
    assert_eq!(
        mark_values.get(&Currency::USD()).unwrap().as_decimal(),
        dec!(100.0)
    );
    assert!(
        portfolio
            .missing_price_instruments(&Venue::test_default(), None)
            .is_empty()
    );
}

#[rstest]
fn test_equity_cash_account_short_position(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let state = get_cash_account(Some("SIM-001"));
    portfolio.update_account(&state);

    // Quote bid=100 / ask=101; short uses ask for mark => notional = 1 * 101
    let last = get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(last).unwrap();
    portfolio.update_quote_tick(&last);

    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Sell,
        Quantity::from("1"),
        Price::new(101.0, 0),
        PositionId::new("P-SHRT1"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    // sign = -1, notional = 1 * 101 = 101 USD, mark_values[USD] = -101
    let mark_values = portfolio.mark_values(&Venue::test_default(), None);
    assert_eq!(
        mark_values.get(&Currency::USD()).unwrap().as_decimal(),
        dec!(-101.0),
    );

    // equity[USD] = balance.total (10) + mark (-101) = -91
    let equity = portfolio.equity(&Venue::test_default(), None);
    assert_eq!(
        equity.get(&Currency::USD()).unwrap().as_decimal(),
        dec!(-91.0),
    );
}

#[rstest]
fn test_equity_cash_account_foreign_settlement_converts(
    simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    // AUD/USD settles in USD, account base currency is EUR, mark-xrate USD->EUR = 0.9
    let mut simple_cache = simple_cache;
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    simple_cache.set_mark_xrate(Currency::USD(), Currency::EUR(), 0.9);

    let config = PortfolioConfig::builder()
        .use_mark_xrates(true)
        .build()
        .unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );

    let state = AccountState::new(
        AccountId::new("SIM-001"),
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::new(1_000.0, Currency::EUR()),
            Money::zero(Currency::EUR()),
            Money::new(1_000.0, Currency::EUR()),
        )],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        Some(Currency::EUR()),
    );
    portfolio.update_account(&state);

    let quote = get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-FX1"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    // notional USD = 1 * 100 = 100, xrate USD->EUR = 0.9, mark_values[EUR] = 90
    let mark_values = portfolio.mark_values(&Venue::test_default(), None);
    assert_eq!(
        mark_values.len(),
        1,
        "mark value should key by base currency only"
    );
    assert_eq!(
        mark_values.get(&Currency::EUR()).unwrap().as_decimal(),
        dec!(90.0),
    );

    // equity[EUR] = balance.total (1000) + mark (90) = 1090
    let equity = portfolio.equity(&Venue::test_default(), None);
    assert_eq!(
        equity.get(&Currency::EUR()).unwrap().as_decimal(),
        dec!(1090.0),
    );
}

#[rstest]
fn test_equity_rounds_once_across_small_foreign_positions(
    simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    // Per-position rounding drops each 0.004 EUR notional to 0; round-once keeps 0.008 -> 0.01
    let mut simple_cache = simple_cache;
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    simple_cache.set_mark_xrate(Currency::USD(), Currency::EUR(), 0.004);

    let config = PortfolioConfig::builder()
        .use_mark_xrates(true)
        .build()
        .unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );

    let state = AccountState::new(
        AccountId::new("SIM-001"),
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::new(1_000.0, Currency::EUR()),
            Money::zero(Currency::EUR()),
            Money::new(1_000.0, Currency::EUR()),
        )],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        Some(Currency::EUR()),
    );
    portfolio.update_account(&state);

    // Long positions mark at the bid; bid 1.0 yields a 1 USD notional per position
    let quote = get_quote_tick(&instrument_audusd, 1.0, 1.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    for position_id in ["P-SMALL1", "P-SMALL2"] {
        let fill = make_fill_for_account(
            &instrument_audusd,
            AccountId::new("SIM-001"),
            OrderSide::Buy,
            Quantity::from("1"),
            Price::new(1.0, instrument_audusd.price_precision()),
            PositionId::new(position_id),
        );
        let position = Position::new(&instrument_audusd, fill);
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
        portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));
    }

    // 2 positions * (1 USD * 0.004) = 0.008 EUR, rounded once to 0.01 (not 0.00)
    let mark_values = portfolio.mark_values(&Venue::test_default(), None);
    assert_eq!(
        mark_values.get(&Currency::EUR()).unwrap().as_decimal(),
        dec!(0.01),
    );

    // equity[EUR] = balance.total (1000) + mark (0.01) = 1000.01
    let equity = portfolio.equity(&Venue::test_default(), None);
    assert_eq!(
        equity.get(&Currency::EUR()).unwrap().as_decimal(),
        dec!(1000.01),
    );
}

#[rstest]
fn test_missing_xrate_flags_instrument(
    simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    thread_local! {
        static WARNINGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    struct MissingXrateWarnings;

    impl log::Log for MissingXrateWarnings {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.target() == "nautilus_portfolio::portfolio"
                && metadata.level() == log::Level::Warn
        }

        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                let message = record.args().to_string();
                if message.starts_with("Cannot calculate unrealized PnL") {
                    WARNINGS.with_borrow_mut(|warnings| warnings.push(message));
                }
            }
        }

        fn flush(&self) {}
    }

    // Account base currency EUR with no mark-xrate configured;
    // calculate_xrate_to_base returns None and the position must surface as unpriced.
    let mut simple_cache = simple_cache;
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();

    let config = PortfolioConfig::builder()
        .use_mark_xrates(true)
        .build()
        .unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );

    let account_id = AccountId::new("SIM-001");
    let state = AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::new(1_000.0, Currency::EUR()),
            Money::zero(Currency::EUR()),
            Money::new(1_000.0, Currency::EUR()),
        )],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        Some(Currency::EUR()),
    );
    portfolio.update_account(&state);

    let quote = get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-MXR1"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    log::set_logger(&MissingXrateWarnings).unwrap();
    log::set_max_level(log::LevelFilter::Warn);
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    WARNINGS.with_borrow(|warnings| {
        assert_eq!(
            warnings.as_slice(),
            ["Cannot calculate unrealized PnL for AUD/USD.SIM: missing exchange rate for USD/EUR"],
        );
    });

    // No xrate data => nothing contributes and the instrument is flagged.
    let mark_values = portfolio.mark_values(&Venue::test_default(), None);
    assert!(mark_values.is_empty());
    assert_eq!(
        portfolio.missing_price_instruments(&Venue::test_default(), None),
        vec![instrument_audusd.id()],
    );
    let snapshot = portfolio.build_snapshot(&account_id).unwrap();

    assert_eq!(
        snapshot.base_currency_equity,
        Some(Money::from("1000.00 EUR"))
    );
    assert!(snapshot.is_stale);
    assert!(snapshot.stale_instruments.is_empty());
    assert!(snapshot.stale_currencies.is_empty());
    assert_eq!(snapshot.unpriced_instruments, vec![instrument_audusd.id()]);
}

#[rstest]
fn test_build_snapshot_conversion_opt_out_has_no_headline_or_staleness(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    simple_cache
        .add_quote(get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0))
        .unwrap();
    let config = PortfolioConfig::builder()
        .convert_to_account_base_currency(false)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );
    portfolio.update_account(&AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from("1000.00 EUR"),
            Money::zero(Currency::EUR()),
            Money::from("1000.00 EUR"),
        )],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        Some(Currency::EUR()),
    ));
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-NATIVE-SNAPSHOT"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let snapshot = portfolio.build_snapshot(&account_id).unwrap();

    assert_eq!(snapshot.base_currency_equity, None);
    assert!(!snapshot.is_stale);
    assert!(snapshot.stale_instruments.is_empty());
    assert!(snapshot.stale_currencies.is_empty());
    assert!(snapshot.unpriced_instruments.is_empty());
    assert!(snapshot.total_equity.contains(&Money::from("1000.00 EUR")));
    assert!(snapshot.total_equity.contains(&Money::from("100.00 USD")));
}

#[rstest]
fn test_build_snapshot_conversion_opt_out_skips_funding_conversion(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_btcusdt: InstrumentAny,
) {
    simple_cache
        .add_instrument(instrument_btcusdt.clone())
        .unwrap();
    simple_cache
        .add_quote(get_quote_tick(
            &instrument_btcusdt,
            40_000.0,
            40_010.0,
            1.0,
            1.0,
        ))
        .unwrap();
    let config = PortfolioConfig::builder()
        .convert_to_account_base_currency(false)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );

    for balances in [&["1000 USDT"][..], &["600 USDT", "0.01 BTC"]] {
        update_multi_currency_account(&mut portfolio, "BINANCE-001", AccountType::Cash, balances);
    }

    let snapshot = portfolio
        .build_snapshot(&AccountId::new("BINANCE-001"))
        .unwrap();

    assert_eq!(snapshot.base_currency_equity, None);
    assert_eq!(snapshot.total_equity.len(), 2);
}

#[rstest]
fn test_flat_venue_clears_missing_price_tracker(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let state = get_cash_account(Some("SIM-001"));
    portfolio.update_account(&state);

    // Open an unpriced position to populate the tracker
    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-FLAT1"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let _ = portfolio.mark_values(&Venue::test_default(), None);
    assert_eq!(
        portfolio.missing_price_instruments(&Venue::test_default(), None),
        vec![instrument_audusd.id()],
    );

    // Flatten the position so positions_open returns empty at the venue
    let closed = Position {
        side: PositionSide::Flat,
        ts_closed: Some(UnixNanos::from(1)),
        ..position
    };

    portfolio
        .cache()
        .borrow_mut()
        .update_position(&closed)
        .unwrap();

    let _ = portfolio.mark_values(&Venue::test_default(), None);
    assert!(
        portfolio
            .missing_price_instruments(&Venue::test_default(), None)
            .is_empty(),
        "flat venue must clear the missing-price tracker entry",
    );
}

#[rstest]
fn test_update_position_with_calculate_account_state_does_not_panic(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    // Regression: update_position previously panicked with a RefCell double-borrow
    // when `calculate_account_state` was true on a margin account.
    let account_state = get_margin_account(None);
    portfolio.update_account(&account_state);

    let mut account = portfolio
        .cache()
        .borrow()
        .account(&account_state.account_id)
        .unwrap()
        .clone();
    account.set_calculate_account_state(true);
    portfolio
        .cache()
        .borrow_mut()
        .update_account(&account)
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.00"))
        .build();
    let mut fill = fill_order(&order);
    fill.position_id = Some(PositionId::new("PT-1"));
    let position = Position::new(&instrument_audusd, fill);

    let last = get_quote_tick(&instrument_audusd, 10510.0, 10511.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(last).unwrap();
    portfolio.update_quote_tick(&last);

    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let opened = get_open_position(&position);
    portfolio.update_position(&PositionEvent::PositionOpened(opened));

    let cached = portfolio
        .cache()
        .borrow()
        .account(&account_state.account_id)
        .unwrap()
        .clone();

    match cached {
        AccountAny::Margin(margin) => assert!(margin.base.calculate_account_state),
        _ => panic!("Expected MarginAccount"),
    }
}

#[rstest]
fn test_update_position_without_account_state_restores_account(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    // An EUR-base account on a USD-settled instrument has no xrate, so the recompute produces
    // no new state and must move the account back rather than drop it.
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_audusd.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100000"))
        .build();
    let mut fill = fill_order(&order);
    fill.position_id = Some(PositionId::new("P-RESTORE"));
    let account_id = fill.account_id;

    let account_state = AccountState::new(
        account_id,
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::new(1_000_000.0, Currency::EUR()),
            Money::zero(Currency::EUR()),
            Money::new(1_000_000.0, Currency::EUR()),
        )],
        vec![],
        true,
        uuid4(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::EUR()),
    );
    let mut account = AccountAny::from(account_state);
    account.set_calculate_account_state(true);
    let starting_balances = account.balances();

    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    simple_cache.add_account(account).unwrap();

    let position = Position::new(&instrument_audusd, fill);
    simple_cache
        .add_position(&position, OmsType::Netting)
        .unwrap();

    let cache = Rc::new(RefCell::new(simple_cache));
    let mut portfolio = Portfolio::new(Rc::new(RefCell::new(clock)), Rc::clone(&cache), None);

    let opened = get_open_position(&position);
    portfolio.update_position(&PositionEvent::PositionOpened(opened));

    let cache_ref = cache.borrow();
    let cached = cache_ref
        .account(&account_id)
        .expect("account must be returned to the cache after a no-op recompute")
        .clone();
    assert_eq!(cached.balances(), starting_balances);
    // The moved-back account keeps its runtime state; an entry rebuilt from the republished
    // `AccountState` instead would lose `calculate_account_state`.
    match cached {
        AccountAny::Margin(margin) => assert!(margin.base.calculate_account_state),
        _ => panic!("Expected MarginAccount"),
    }
    assert_eq!(
        cache_ref
            .account_for_venue(&instrument_audusd.id().venue)
            .unwrap()
            .id(),
        account_id
    );
}

#[rstest]
fn test_update_position_margin_state_across_multiple_open_positions(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    // Regression for the borrow-instead-of-clone refactor of `update_position`:
    // the margin `calculate_account_state` path now borrows every open position
    // straight from the cache (a non-trivial `Vec<&Position>` when more than one
    // is open) and holds that shared borrow while computing the account state,
    // then releases it before taking the exclusive borrow that persists the
    // account. This exercises the borrow scoping end-to-end with >1 position and
    // pins the borrowed-vs-cloned net-position equivalence.
    let account_state = get_margin_account(None);
    portfolio.update_account(&account_state);

    let mut account = portfolio
        .cache()
        .borrow()
        .account(&account_state.account_id)
        .unwrap()
        .clone();
    account.set_calculate_account_state(true);
    portfolio
        .cache()
        .borrow_mut()
        .update_account(&account)
        .unwrap();

    let last = get_quote_tick(&instrument_audusd, 10510.0, 10511.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(last).unwrap();
    portfolio.update_quote_tick(&last);

    // Two separate open BUY positions on the same instrument (hedging OMS).
    let mut expected_net = Decimal::ZERO;

    for position_id in ["PT-1", "PT-2"] {
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_audusd.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.00"))
            .build();
        let mut fill = fill_order(&order);
        fill.position_id = Some(PositionId::new(position_id));
        let position = Position::new(&instrument_audusd, fill);
        expected_net += position.signed_decimal_qty();
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
        let opened = get_open_position(&position);
        portfolio.update_position(&PositionEvent::PositionOpened(opened));
    }

    // The borrowed open positions yield the same net as summing each leg directly.
    assert_eq!(
        portfolio.net_position(&instrument_audusd.id()),
        expected_net
    );
    assert!(portfolio.is_net_long(&instrument_audusd.id()));

    // Account state was computed and persisted without a RefCell double-borrow.
    let cached = portfolio
        .cache()
        .borrow()
        .account(&account_state.account_id)
        .unwrap()
        .clone();

    match cached {
        AccountAny::Margin(margin) => assert!(margin.base.calculate_account_state),
        _ => panic!("Expected MarginAccount"),
    }
}

#[rstest]
fn test_initialize_positions_arms_snapshot_timer_for_reconciled_venues(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();

    let config = PortfolioConfig::builder()
        .snapshot_interval_ms(1_000)
        .build()
        .unwrap();

    // Pre-populate the cache with an open position BEFORE the Portfolio exists,
    // mimicking live-node state after startup reconciliation.
    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-INIT1"),
    );
    let position = Position::new(&instrument_audusd, fill);
    simple_cache
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );

    let state = get_cash_account(Some("SIM-001"));
    portfolio.update_account(&state);

    // No PositionEvent has fired; only initialize_positions drives the arm
    portfolio.initialize_positions();

    let expected_name = format!("portfolio_snapshot.{}", AccountId::new("SIM-001"));
    let names: Vec<String> = portfolio
        .clock()
        .borrow()
        .timer_names()
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    assert!(
        names.contains(&expected_name),
        "initialize_positions should arm snapshot timer for reconciled venues; had {names:?}"
    );
}

#[allow(
    clippy::match_wildcard_for_single_variants,
    reason = "wildcard covers dependency cfg-gated callback variants in workspace feature builds"
)]
#[rstest]
fn test_emit_snapshot_publishes_and_appends_to_ring(instrument_audusd: InstrumentAny) {
    use nautilus_common::{
        msgbus::{self, TypedHandler},
        timer::TimeEventCallback,
    };

    let mut simple_cache = Cache::new(None, None);
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();

    let test_clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(simple_cache));
    let clock = Rc::clone(&test_clock) as Rc<RefCell<dyn Clock>>;

    let config = PortfolioConfig::builder()
        .equity_curve(false)
        .snapshot_interval_ms(1_000)
        .build()
        .unwrap();
    let mut portfolio = Portfolio::new(clock, cache, Some(config));

    // Capture published snapshots
    let captured: Rc<RefCell<Vec<PortfolioSnapshot>>> = Rc::new(RefCell::new(Vec::new()));
    let captured_ref = Rc::clone(&captured);
    let handler = TypedHandler::from(move |snap: &PortfolioSnapshot| {
        captured_ref.borrow_mut().push(snap.clone());
    });
    msgbus::subscribe_portfolio_snapshot("events.portfolio.*".into(), handler, Some(10));

    let state = get_cash_account(Some("SIM-001"));
    portfolio.update_account(&state);

    let quote = get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-EMIT1"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    // Advance VirtualClock past the 1s interval and invoke the matched handler
    let events = test_clock
        .borrow_mut()
        .advance_time(UnixNanos::from(1_500_000_000_u64), true);
    let handlers = test_clock.borrow().match_handlers(events);
    assert_eq!(handlers.len(), 1, "exactly one timer fire expected");
    for h in handlers {
        match h.callback {
            TimeEventCallback::RustLocal(cb) => cb(h.event),
            _ => panic!("expected RustLocal callback"),
        }
    }

    // Snapshot landed on the msgbus and in the ring
    assert_eq!(captured.borrow().len(), 1);

    let snap = captured.borrow()[0].clone();
    assert_eq!(snap.account_id, AccountId::new("SIM-001"));
    assert_eq!(
        snap.total_equity
            .iter()
            .find(|m| m.currency == Currency::USD())
            .unwrap()
            .as_decimal(),
        dec!(110.0)
    );

    let ring = portfolio.snapshots(&AccountId::new("SIM-001"));
    assert_eq!(ring.len(), 1);
    assert_eq!(ring[0].event_id, snap.event_id);
}

#[rstest]
fn test_reset_cancels_snapshot_timers(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();

    let config = PortfolioConfig::builder()
        .snapshot_interval_ms(1_000)
        .build()
        .unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );

    let state = get_cash_account(Some("SIM-001"));
    portfolio.update_account(&state);

    let quote = get_quote_tick(&instrument_audusd, 100.0, 101.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);

    let fill = make_fill_for_account(
        &instrument_audusd,
        AccountId::new("SIM-001"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::new(100.0, 0),
        PositionId::new("P-RST1"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let account_id = AccountId::new("SIM-001");
    let snapshot_timer_name = format!("portfolio_snapshot.{account_id}");
    let equity_curve_timer_name = format!("portfolio_equity_curve.{account_id}");
    for timer_name in [&snapshot_timer_name, &equity_curve_timer_name] {
        assert!(
            portfolio
                .clock()
                .borrow()
                .timer_names()
                .contains(&timer_name.as_str())
        );
    }

    portfolio.reset();

    for timer_name in [&snapshot_timer_name, &equity_curve_timer_name] {
        assert!(
            !portfolio
                .clock()
                .borrow()
                .timer_names()
                .contains(&timer_name.as_str()),
            "reset() should cancel {timer_name}"
        );
    }
    assert!(portfolio.snapshots(&account_id).is_empty());

    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));

    assert_eq!(portfolio.snapshots(&account_id).len(), 1);
    assert!(
        portfolio
            .clock()
            .borrow()
            .timer_names()
            .contains(&equity_curve_timer_name.as_str())
    );
}

#[rstest]
fn test_portfolio_statistics_returns_snapshot(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );

    let account_state = get_cash_account(Some(account_id.as_str()));
    portfolio.update_account(&account_state);

    let position_id = PositionId::new("P-STATS-1");
    let fill_open = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("100000"),
        Price::new(0.80000, instrument_audusd.price_precision()),
        position_id,
    );
    let mut position = Position::new(&instrument_audusd, fill_open);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    let fill_close = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Sell,
        Quantity::from("100000"),
        Price::new(0.80100, instrument_audusd.price_precision()),
        position_id,
    );
    position.apply(&fill_close);
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionClosed(get_close_position(
        &position,
    )));

    let snapshot = portfolio.statistics();

    assert!(!snapshot.pnls.is_empty());
    assert!(
        snapshot
            .pnls
            .values()
            .all(|m| m.contains_key("PnL (total)"))
    );
}

#[rstest]
#[case::starting_money_range(true, MONEY_RAW_MAX / 2 + 1)]
#[case::current_money_range(false, MONEY_RAW_MAX / 2 + 1)]
#[case::starting_large_balance(true, MONEY_RAW_MAX / 4 * 3)]
#[case::current_large_balance(false, MONEY_RAW_MAX / 4 * 3)]
#[case::negative_current_balance(false, -(MONEY_RAW_MAX / 4 * 3))]
fn test_portfolio_statistics_handles_balance_overflow(
    simple_cache: Cache,
    clock: VirtualClock,
    #[case] overflow_starting: bool,
    #[case] raw: MoneyRaw,
) {
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );

    let usd = Currency::USD();
    let eur = Currency::EUR();

    let large_balance = Money::from_raw(raw, usd);
    let small = Money::from("10 USD");
    let (starting, current) = if overflow_starting {
        (large_balance, small)
    } else {
        (small, large_balance)
    };

    for account_id in [AccountId::new("SIM1-001"), AccountId::new("SIM2-001")] {
        for (ts, usd_amount, eur_amount) in [
            (UnixNanos::from(1), starting, Money::from("10 EUR")),
            (UnixNanos::from(2), current, Money::from("11 EUR")),
        ] {
            portfolio.update_account(&AccountState::new(
                account_id,
                AccountType::Margin,
                vec![
                    AccountBalance::new(usd_amount, Money::zero(usd), usd_amount),
                    AccountBalance::new(eur_amount, Money::zero(eur), eur_amount),
                ],
                vec![],
                true,
                UUID4::new(),
                ts,
                ts,
                None,
            ));
        }
    }

    let error = portfolio.try_analyzer().unwrap_err();
    let analyzer = portfolio.analyzer();
    let statistics = portfolio.statistics();

    assert_eq!(error.to_string(), "Cannot sum portfolio balances for USD");
    assert_eq!(
        analyzer.account_balances_starting,
        IndexMap::from([(eur, Money::from("20 EUR"))])
    );
    assert_eq!(
        analyzer.account_balances,
        IndexMap::from([(eur, Money::from("22 EUR"))])
    );
    assert_eq!(statistics.pnls.len(), 1);
    assert_eq!(statistics.pnls["EUR"]["PnL (total)"], 2.0);
    assert_eq!(statistics.pnls["EUR"]["PnL% (total)"], 10.0);

    #[cfg(feature = "python")]
    {
        use nautilus_portfolio::python::PyPortfolio;
        use pyo3::{Py, Python, prelude::PyAnyMethods};

        Python::initialize();
        Python::attach(|py| {
            let portfolio = PyPortfolio::from_rc(Rc::new(RefCell::new(portfolio)));
            let portfolio = Py::new(py, portfolio).unwrap();
            let error = portfolio.bind(py).call_method0("statistics").unwrap_err();
            assert_eq!(
                error.to_string(),
                "ValueError: Cannot sum portfolio balances for USD"
            );
        });
    }
}

/// Counts the inputs of each category so a missing or empty feed is distinguishable.
#[derive(Debug)]
struct InputCountStatistic;

impl PortfolioStatistic for InputCountStatistic {
    type Item = f64;

    fn name(&self) -> String {
        "Input Count".to_string()
    }

    fn calculate_from_returns(&self, returns: &Returns) -> Option<f64> {
        Some(returns.len() as f64)
    }

    fn calculate_from_realized_pnls(&self, realized_pnls: &[f64]) -> Option<f64> {
        Some(realized_pnls.len() as f64)
    }

    fn calculate_from_positions(&self, positions: &[Position]) -> Option<f64> {
        Some(positions.len() as f64)
    }
}

#[rstest]
fn test_registered_statistic_reaches_portfolio_statistics(
    mut simple_cache: Cache,
    clock: VirtualClock,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("SIM-001");
    simple_cache
        .add_instrument(instrument_audusd.clone())
        .unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );

    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));

    let position_id = PositionId::new("P-CUSTOM-1");
    let fill_open = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("100000"),
        Price::new(0.80000, instrument_audusd.price_precision()),
        position_id,
    );
    let mut position = Position::new(&instrument_audusd, fill_open);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    // A non-zero close timestamp is what records the position return, so the returns
    // category has authoritative input to assert against.
    let fill_close = OrderFilledSpec::builder()
        .instrument_id(instrument_audusd.id())
        .client_order_id(ClientOrderId::new("O-P-CUSTOM-1-SELL"))
        .venue_order_id(VenueOrderId::new("V-P-CUSTOM-1-SELL"))
        .account_id(account_id)
        .trade_id(TradeId::new("T-P-CUSTOM-1-SELL"))
        .order_side(OrderSide::Sell)
        .last_qty(Quantity::from("100000"))
        .last_px(Price::new(0.80100, instrument_audusd.price_precision()))
        .currency(instrument_audusd.settlement_currency())
        .position_id(position_id)
        .ts_event(UnixNanos::from(NANOSECONDS_IN_DAY))
        .build();
    position.apply(&fill_close);
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionClosed(get_close_position(
        &position,
    )));

    let statistic: Statistic = Arc::new(InputCountStatistic);
    portfolio.register_statistic(Arc::clone(&statistic));

    // Post-run analysis logging seeds its analyzer from this same map.
    let registered = portfolio.registered_statistics();

    assert!(registered.contains_key("Input Count"));
    assert!(registered.contains_key("Long Ratio"));

    // A second query proves the registration outlives the analyzer built for the first.
    for _ in 0..2 {
        let statistics = portfolio.statistics();

        assert_eq!(statistics.returns_series.len(), 1);
        assert_eq!(statistics.general["Input Count"], 1.0);
        assert_eq!(statistics.pnls["USD"]["Input Count"], 1.0);
        assert_eq!(statistics.returns["Input Count"], 1.0);
        assert!(statistics.general.contains_key("Long Ratio"));
    }

    portfolio.deregister_statistic(&statistic);
    let statistics = portfolio.statistics();

    assert!(!statistics.general.contains_key("Input Count"));
    assert!(!statistics.returns.contains_key("Input Count"));
    assert!(statistics.general.contains_key("Long Ratio"));
}

#[rstest]
fn test_deregister_statistics_clears_defaults(simple_cache: Cache, clock: VirtualClock) {
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );
    portfolio.update_account(&get_cash_account(Some("SIM-001")));

    assert!(!portfolio.registered_statistics().is_empty());

    portfolio.deregister_statistics();

    assert!(portfolio.registered_statistics().is_empty());
    assert!(portfolio.statistics().general.is_empty());
}

/// A pending SELL on an instrument with no base currency locks nothing, across both
/// `base_currency() == None` instrument types and both cash-account shapes.
#[rstest]
#[case::binary_option_multi_currency(true, false)]
#[case::binary_option_single_currency(true, true)]
#[case::equity_multi_currency(false, false)]
#[case::equity_single_currency(false, true)]
fn test_update_orders_open_cash_account_sell_no_base_currency_locks_nothing(
    #[case] use_binary_option: bool,
    #[case] account_has_base_currency: bool,
    mut simple_cache: Cache,
    clock: VirtualClock,
) {
    let (instrument, quantity, price) = if use_binary_option {
        (
            InstrumentAny::BinaryOption(binary_option()),
            Quantity::from("5"),
            Price::from("0.500"),
        )
    } else {
        (
            InstrumentAny::Equity(equity_aapl()),
            Quantity::from("10"),
            Price::from("100.00"),
        )
    };
    assert!(
        instrument.base_currency().is_none(),
        "fixture must model no base currency"
    );
    let venue = instrument.id().venue;
    let quote = instrument.quote_currency();
    simple_cache.add_instrument(instrument.clone()).unwrap();

    let account = AccountId::new(format!("{venue}-001"));
    // The portfolio skips balance recalculation unless the account calculates its own state.
    let mut account_any = AccountAny::from(cash_account_for(
        venue,
        quote,
        account_has_base_currency.then_some(quote),
    ));
    account_any.set_calculate_account_state(true);
    simple_cache.add_account(account_any).unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(quantity)
        .price(price)
        .build();
    open_order(&mut portfolio, &mut order, account);

    let locked = portfolio.balances_locked(&venue, None);
    assert!(
        locked
            .get(&quote)
            .is_none_or(|money| money.as_decimal().is_zero()),
        "SELL must lock nothing, found: {locked:?}"
    );
}

/// Pairs with the SELL cases: without a lock that does fire, a zero SELL lock would be
/// indistinguishable from a harness that never locks.
#[rstest]
#[case::binary_option_multi_currency(true, false, dec!(2.50))]
#[case::binary_option_single_currency(true, true, dec!(2.50))]
#[case::equity_multi_currency(false, false, dec!(1000.00))]
#[case::equity_single_currency(false, true, dec!(1000.00))]
fn test_update_orders_open_cash_account_buy_no_base_currency_locks_notional(
    #[case] use_binary_option: bool,
    #[case] account_has_base_currency: bool,
    #[case] expected: Decimal,
    mut simple_cache: Cache,
    clock: VirtualClock,
) {
    let (instrument, quantity, price) = if use_binary_option {
        (
            InstrumentAny::BinaryOption(binary_option()),
            Quantity::from("5"),
            Price::from("0.500"),
        )
    } else {
        (
            InstrumentAny::Equity(equity_aapl()),
            Quantity::from("10"),
            Price::from("100.00"),
        )
    };
    let venue = instrument.id().venue;
    let quote = instrument.quote_currency();
    simple_cache.add_instrument(instrument.clone()).unwrap();

    let account = AccountId::new(format!("{venue}-001"));
    let mut account_any = AccountAny::from(cash_account_for(
        venue,
        quote,
        account_has_base_currency.then_some(quote),
    ));
    account_any.set_calculate_account_state(true);
    simple_cache.add_account(account_any).unwrap();
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        None,
    );

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(quantity)
        .price(price)
        .build();
    open_order(&mut portfolio, &mut order, account);

    assert_eq!(
        portfolio
            .balances_locked(&venue, None)
            .get(&quote)
            .expect("BUY must lock the notional")
            .as_decimal(),
        expected,
    );
}

/// A cash account for `venue` funded in `currency`. `base_currency` selects the single-currency
/// shape (`Some`) or the multi-currency shape (`None`).
fn cash_account_for(
    venue: Venue,
    currency: Currency,
    base_currency: Option<Currency>,
) -> AccountState {
    AccountState::new(
        AccountId::new(format!("{venue}-001")),
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::new(10_000.0, currency),
            Money::zero(currency),
            Money::new(10_000.0, currency),
        )],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        base_currency,
    )
}

/// Drives an order to `Accepted`. The shared `submit_order`/`accept_order` helpers stamp the
/// default stub account, which the portfolio would not resolve for this venue.
fn open_order(portfolio: &mut Portfolio, order: &mut OrderAny, account: AccountId) {
    portfolio
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let submitted = order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        account,
        uuid4(),
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Submitted(submitted))
        .expect("cache should accept the submitted order");
    portfolio.update_order(&OrderEventAny::Submitted(submitted));

    let accepted = order_accepted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        account,
        order.venue_order_id().unwrap_or(VenueOrderId::new("1")),
        uuid4(),
    );
    order.apply(OrderEventAny::Accepted(accepted)).unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .update_order(&OrderEventAny::Accepted(accepted))
        .expect("cache should accept the accepted order");
    portfolio.update_order(&OrderEventAny::Accepted(accepted));
}

fn open_position_at(
    portfolio: &mut Portfolio,
    instrument: InstrumentAny,
    account_id: AccountId,
    side: OrderSide,
    px: f64,
    bid: f64,
    ask: f64,
) -> InstrumentAny {
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    portfolio.update_account(&get_cash_account(Some(account_id.as_str())));
    set_quote(portfolio, &instrument, bid, ask, "1");

    let fill = make_fill_for_account(
        &instrument,
        account_id,
        side,
        Quantity::from("1"),
        Price::new(px, instrument.price_precision()),
        PositionId::new("P-NEG-PRICE"),
    );
    let position = Position::new(&instrument, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));
    instrument
}

fn set_quote(
    portfolio: &mut Portfolio,
    instrument: &InstrumentAny,
    bid: f64,
    ask: f64,
    size: &str,
) {
    let quote = QuoteTick::new(
        instrument.id(),
        Price::new(bid, instrument.price_precision()),
        Price::new(ask, instrument.price_precision()),
        Quantity::from(size),
        Quantity::from(size),
        0.into(),
        0.into(),
    );
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    portfolio.update_quote_tick(&quote);
}

#[rstest]
#[case::futures_spread_negative(InstrumentAny::FuturesSpread(futures_spread_es()), -5.0, -4.9, 5.0)]
#[case::futures_spread_zero(InstrumentAny::FuturesSpread(futures_spread_es()), 0.0, 0.1, 10.0)]
#[case::futures_negative(
    InstrumentAny::FuturesContract(futures_contract_es(None, None)),
    -5.0,
    -4.9,
    5.0
)]
#[case::spot_commodity_negative(InstrumentAny::Commodity(commodity_gold()), -5.0, -4.9, 5.0)]
fn test_unrealized_pnl_values_negative_price_instrument_at_non_positive_quote(
    mut portfolio: Portfolio,
    #[case] instrument: InstrumentAny,
    #[case] bid: f64,
    #[case] ask: f64,
    #[case] expected_pnl: f64,
) {
    let account_id = AccountId::new("SIM-001");
    let instrument = open_position_at(
        &mut portfolio,
        instrument,
        account_id,
        OrderSide::Buy,
        -10.0,
        bid,
        ask,
    );
    let venue = instrument.id().venue;

    // Long 1 @ -10.00 marked at the bid with multiplier 1
    assert_eq!(
        portfolio.unrealized_pnl(&instrument.id()),
        Some(Money::new(expected_pnl, Currency::USD()))
    );
    let snapshot = portfolio.build_snapshot(&account_id).unwrap();
    assert!(!snapshot.is_stale);
    assert!(snapshot.unpriced_instruments.is_empty());
    assert!(portfolio.missing_price_instruments(&venue, None).is_empty());
}

#[rstest]
fn test_unrealized_pnl_does_not_carry_positive_price_over_negative_quote(mut portfolio: Portfolio) {
    let account_id = AccountId::new("SIM-001");
    let spread = InstrumentAny::FuturesSpread(futures_spread_es());
    let instrument = open_position_at(
        &mut portfolio,
        spread,
        account_id,
        OrderSide::Buy,
        4.0,
        5.0,
        5.1,
    );
    assert_eq!(
        portfolio.unrealized_pnl(&instrument.id()),
        Some(Money::new(1.0, Currency::USD()))
    );

    set_quote(&mut portfolio, &instrument, -2.0, -1.9, "1");

    // Long 1 @ 4.00 marked at bid -2.00 with multiplier 1
    assert_eq!(
        portfolio.unrealized_pnl(&instrument.id()),
        Some(Money::new(-6.0, Currency::USD()))
    );
    let snapshot = portfolio.build_snapshot(&account_id).unwrap();
    assert!(!snapshot.is_stale);
    assert!(snapshot.stale_instruments.is_empty());
}

// Options value their premium linearly even when inverse, so an inverse option is marked at a
// zero bid like any other option
#[rstest]
fn test_unrealized_pnl_values_inverse_option_at_zero_quote(mut portfolio: Portfolio) {
    let account_id = AccountId::new("SIM-001");
    let mut option = crypto_option_btc_deribit(3, 1, Price::from("0.001"), Quantity::from("0.1"));
    option.is_inverse = true;
    let option = InstrumentAny::CryptoOption(option);
    let instrument = open_position_at(
        &mut portfolio,
        option,
        account_id,
        OrderSide::Buy,
        0.05,
        0.0,
        0.001,
    );

    // Long 1 @ 0.050 marked at bid 0.000 with multiplier 1, in the BTC settlement currency
    assert_eq!(
        portfolio.unrealized_pnl(&instrument.id()),
        Some(Money::new(-0.05, Currency::BTC()))
    );
    let snapshot = portfolio.build_snapshot(&account_id).unwrap();
    assert!(!snapshot.is_stale);
    assert!(snapshot.unpriced_instruments.is_empty());
}

// Inverse futures spread notional divides by price, so a price at or below zero is skipped and the
// last valid price carried forward, even though the class allows negative prices
#[rstest]
#[case::zero(0.0, 0.5)]
#[case::negative(-5.0, -4.5)]
fn test_unrealized_pnl_carries_price_over_non_positive_quote_for_inverse_spread(
    mut portfolio: Portfolio,
    #[case] bid: f64,
    #[case] ask: f64,
) {
    let account_id = AccountId::new("SIM-001");
    let mut spread = crypto_futures_spread_btc_deribit();
    spread.is_inverse = true;
    let spread = InstrumentAny::CryptoFuturesSpread(spread);
    let instrument = open_position_at(
        &mut portfolio,
        spread,
        account_id,
        OrderSide::Buy,
        50.0,
        60.0,
        60.5,
    );
    let pnl_at_last_valid_price = portfolio.unrealized_pnl(&instrument.id());
    assert!(pnl_at_last_valid_price.is_some());

    set_quote(&mut portfolio, &instrument, bid, ask, "1");

    assert_eq!(
        portfolio.unrealized_pnl(&instrument.id()),
        pnl_at_last_valid_price
    );
    let snapshot = portfolio.build_snapshot(&account_id).unwrap();
    assert!(snapshot.stale_instruments.contains(&instrument.id()));
}

// An empty quote side can arrive as a zero price with zero size, which is not a mark
#[rstest]
fn test_unrealized_pnl_skips_empty_zero_quote_side(mut portfolio: Portfolio) {
    let account_id = AccountId::new("SIM-001");
    let mut option = crypto_option_btc_deribit(3, 1, Price::from("0.001"), Quantity::from("0.1"));
    option.is_inverse = true;
    let option = InstrumentAny::CryptoOption(option);
    let instrument = open_position_at(
        &mut portfolio,
        option,
        account_id,
        OrderSide::Sell,
        0.05,
        0.04,
        0.05,
    );

    set_quote(&mut portfolio, &instrument, 0.0, 0.0, "0");

    // Short 1 @ 0.050 still marked at the last ask 0.050
    assert_eq!(
        portfolio.unrealized_pnl(&instrument.id()),
        Some(Money::new(0.0, Currency::BTC()))
    );
    let snapshot = portfolio.build_snapshot(&account_id).unwrap();
    assert!(snapshot.stale_instruments.contains(&instrument.id()));
}

#[rstest]
#[case(OrderSide::Buy, "5.00", "9500 USD", "0 USD", "10000 USD")]
#[case(OrderSide::Sell, "5.00", "10500 USD", "0 USD", "10000 USD")]
#[case(OrderSide::Buy, "6.00", "9500 USD", "100 USD", "10100 USD")]
#[case(OrderSide::Sell, "6.00", "10500 USD", "-100 USD", "9900 USD")]
fn test_margin_option_equity(
    mut portfolio: Portfolio,
    #[case] side: OrderSide,
    #[case] mark: &str,
    #[case] cash: &str,
    #[case] pnl: &str,
    #[case] equity: &str,
) {
    let instrument = InstrumentAny::OptionContract(option_contract_appl());
    let account_id = AccountId::new("OPRA-001");
    let mut state = get_margin_account(Some(account_id.as_str()));
    state.balances = vec![AccountBalance::new(
        Money::from("10000 USD"),
        Money::from("0 USD"),
        Money::from("10000 USD"),
    )];
    portfolio.update_account(&state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_mark_price(MarkPriceUpdate::new(
            instrument.id(),
            Price::from(mark),
            0.into(),
            0.into(),
        ))
        .unwrap();
    let fill = make_fill_for_account(
        &instrument,
        account_id,
        side,
        Quantity::from("100"),
        Price::from("5.00"),
        PositionId::new("P-OPTION"),
    );
    portfolio.update_order(&OrderEventAny::Filled(fill.clone()));
    let position = Position::new(&instrument, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));
    let venue = instrument.id().venue;
    let snapshot = portfolio.build_snapshot(&account_id).unwrap();
    assert_eq!(usd_balance_total(&portfolio, account_id), Money::from(cash));
    assert_eq!(snapshot.unrealized_pnls, vec![Money::from(pnl)]);
    assert_eq!(
        portfolio.equity(&venue, Some(&account_id))[&Currency::USD()],
        Money::from(equity)
    );
    assert_eq!(
        portfolio.equity(&venue, None)[&Currency::USD()],
        Money::from(equity)
    );
    assert_eq!(snapshot.total_equity, vec![Money::from(equity)]);
}

#[rstest]
#[case::representable(true)]
#[case::unrepresentable(false)]
fn test_margin_option_snapshot_combines_cash_before_money_conversion(
    mut portfolio: Portfolio,
    #[case] cash_offsets: bool,
) {
    let instrument = InstrumentAny::OptionContract(option_contract_appl());
    let account_id = AccountId::new("OPRA-001");
    let value = Money::from_raw(MONEY_RAW_MAX / 4 * 3, Currency::USD()).as_decimal();
    let expected_equity = Money::from_decimal(value, Currency::USD()).unwrap();
    let cash = if cash_offsets {
        Money::from_decimal(-value, Currency::USD()).unwrap()
    } else {
        Money::zero(Currency::USD())
    };

    let mut state = get_margin_account(Some(account_id.as_str()));
    state.balances = vec![AccountBalance::new(
        cash,
        Money::zero(Currency::USD()),
        cash,
    )];
    portfolio.update_account(&state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    let price = Price::from_decimal(value).unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_mark_price(MarkPriceUpdate::new(
            instrument.id(),
            price,
            0.into(),
            0.into(),
        ))
        .unwrap();

    for position_id in [PositionId::new("P-LARGE-1"), PositionId::new("P-LARGE-2")] {
        let fill = make_fill_for_account(
            &instrument,
            account_id,
            OrderSide::Buy,
            Quantity::from("1"),
            price,
            position_id,
        );
        let position = Position::new(&instrument, fill);
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
    }

    let snapshot = portfolio.build_snapshot(&account_id);

    if !cash_offsets {
        assert_eq!(snapshot, None);
        return;
    }

    let snapshot = snapshot.unwrap();
    assert_eq!(snapshot.unrealized_pnls, vec![Money::zero(Currency::USD())]);
    assert_eq!(snapshot.total_equity, vec![expected_equity]);
    assert_eq!(
        portfolio.equity(&instrument.id().venue, Some(&account_id))[&Currency::USD()],
        expected_equity
    );
    assert_eq!(snapshot.unpriced_instruments, Vec::<InstrumentId>::new());
    assert!(!snapshot.is_stale);
}

#[rstest]
#[case(OrderSide::Buy, "5.00", "0 USD", "10000 USD")]
#[case(OrderSide::Sell, "5.00", "0 USD", "10000 USD")]
#[case(OrderSide::Buy, "6.00", "100 USD", "10100 USD")]
#[case(OrderSide::Sell, "6.00", "-100 USD", "9900 USD")]
fn test_margin_reported_option_equity_preserves_pnl_valuation(
    mut portfolio: Portfolio,
    #[case] side: OrderSide,
    #[case] mark: &str,
    #[case] pnl: &str,
    #[case] equity: &str,
) {
    let instrument = InstrumentAny::OptionContract(option_contract_appl());
    let account_id = AccountId::new("OPRA-001");
    let mut state = get_margin_account(Some(account_id.as_str()));
    state.balances = vec![AccountBalance::new(
        Money::from("10000 USD"),
        Money::zero(Currency::USD()),
        Money::from("10000 USD"),
    )];
    portfolio.update_account(&state);
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_mark_price(MarkPriceUpdate::new(
            instrument.id(),
            Price::from(mark),
            0.into(),
            0.into(),
        ))
        .unwrap();
    let fill = make_fill_for_account(
        &instrument,
        account_id,
        side,
        Quantity::from("100"),
        Price::from("5.00"),
        PositionId::new("P-REPORTED"),
    );
    portfolio.update_order(&OrderEventAny::Filled(fill.clone()));
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&Position::new(&instrument, fill), OmsType::Hedging)
        .unwrap();
    let snapshot = portfolio.build_snapshot(&account_id).unwrap();
    assert_eq!(
        usd_balance_total(&portfolio, account_id),
        Money::from("10000 USD")
    );
    assert_eq!(snapshot.unrealized_pnls, vec![Money::from(pnl)]);
    assert_eq!(snapshot.total_equity, vec![Money::from(equity)]);
    assert_eq!(
        portfolio.equity(&instrument.id().venue, Some(&account_id))[&Currency::USD()],
        Money::from(equity)
    );
    assert_eq!(
        portfolio.equity(&instrument.id().venue, None)[&Currency::USD()],
        Money::from(equity)
    );
}

#[rstest]
fn test_margin_equity_mixes_calculated_and_reported_accounts(mut portfolio: Portfolio) {
    let instrument = InstrumentAny::OptionContract(option_contract_appl());
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_mark_price(MarkPriceUpdate::new(
            instrument.id(),
            Price::from("6.00"),
            0.into(),
            0.into(),
        ))
        .unwrap();

    for (account_id, calculated, cash, side, quantity, entry, pnl, equity) in [
        (
            "OPRA-001",
            true,
            "9500 USD",
            OrderSide::Buy,
            "100",
            "5.00",
            "100 USD",
            "10100 USD",
        ),
        (
            "OPRA-002",
            false,
            "10500 USD",
            OrderSide::Sell,
            "40",
            "4.00",
            "-80 USD",
            "10420 USD",
        ),
    ] {
        let account_id = AccountId::new(account_id);
        let mut state = get_margin_account(Some(account_id.as_str()));
        state.balances = vec![AccountBalance::new(
            Money::from(cash),
            Money::zero(Currency::USD()),
            Money::from(cash),
        )];
        portfolio.update_account(&state);
        portfolio
            .cache()
            .borrow_mut()
            .account_mut(&account_id)
            .unwrap()
            .set_calculate_account_state(calculated);
        let fill = make_fill_for_account(
            &instrument,
            account_id,
            side,
            Quantity::from(quantity),
            Price::from(entry),
            PositionId::new(format!("P-{account_id}")),
        );
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&Position::new(&instrument, fill), OmsType::Hedging)
            .unwrap();
        let snapshot = portfolio.build_snapshot(&account_id).unwrap();
        assert_eq!(snapshot.unrealized_pnls, vec![Money::from(pnl)]);
        assert_eq!(snapshot.total_equity, vec![Money::from(equity)]);
        assert_eq!(
            portfolio.equity(&instrument.id().venue, Some(&account_id))[&Currency::USD()],
            Money::from(equity)
        );
    }

    assert_eq!(
        portfolio.unrealized_pnl(&instrument.id()),
        Some(Money::from("20 USD"))
    );
    assert_eq!(
        portfolio.equity(&instrument.id().venue, None)[&Currency::USD()],
        Money::from("10020 USD")
    );
}

fn cash_balances_info() -> Params {
    Params::new(IndexMap::from([(
        BALANCES_ARE_CASH_INFO_KEY.to_string(),
        true.into(),
    )]))
}

#[rstest]
#[case::stock(
    InstrumentAny::Equity(equity_aapl()),
    "150.00",
    "160.00",
    "11000 USD",
    "26000 USD"
)]
#[case::commodity(
    InstrumentAny::Commodity(commodity_gold()),
    "2000.00",
    "2010.00",
    "11000 USD",
    "211000 USD"
)]
#[case::option(
    InstrumentAny::OptionContract(option_contract_appl()),
    "5.00",
    "6.00",
    "10100 USD",
    "10600 USD"
)]
#[case::futures_style_option(
    { let mut option = option_contract_appl(); option.premium_style = Some(OptionPremiumStyle::FuturesStyle); InstrumentAny::OptionContract(option) },
    "5.00",
    "6.00",
    "10100 USD",
    "10000 USD"
)]
#[case::crypto_pair(
    InstrumentAny::CurrencyPair(default_fx_ccy(Symbol::from("BTC/USD"), None)),
    "150.00",
    "160.00",
    "11000 USD",
    "26000 USD"
)]
#[case::fiat_pair(
    InstrumentAny::CurrencyPair(audusd_sim()),
    "0.70000",
    "0.80000",
    "10010 USD",
    "10000 USD"
)]
#[case::future(
    InstrumentAny::FuturesContract(futures_contract_es(None, None)),
    "5.00",
    "6.00",
    "10100 USD",
    "10000 USD"
)]
#[case::futures_spread(
    InstrumentAny::FuturesSpread(futures_spread_es()),
    "5.00",
    "6.00",
    "10100 USD",
    "10000 USD"
)]
#[case::cfd(
    InstrumentAny::Cfd(cfd_gold()),
    "2000.00",
    "2010.00",
    "11000 USD",
    "11000 USD"
)]
fn test_margin_reported_equity_with_cash_balances(
    mut portfolio: Portfolio,
    #[case] instrument: InstrumentAny,
    #[case] entry: &str,
    #[case] mark: &str,
    #[case] net_value_equity: &str,
    #[case] cash_equity: &str,
    #[values(false, true)] balances_are_cash: bool,
) {
    let account_id = AccountId::new("SIM-001");
    let venue = instrument.id().venue;
    let cash = Money::from("10000 USD");
    let mut state = get_margin_account(Some(account_id.as_str()));
    state.balances = vec![AccountBalance::new(
        cash,
        Money::zero(Currency::USD()),
        cash,
    )];
    portfolio.update_account(&state.with_info(balances_are_cash.then(cash_balances_info)));
    let fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("100"),
        Price::from(entry),
        PositionId::new("P-CASH"),
    );
    {
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_instrument(instrument.clone()).unwrap();
        cache
            .add_position(&Position::new(&instrument, fill), OmsType::Hedging)
            .unwrap();
    }

    for _ in 0..2 {
        let snapshot = portfolio.build_snapshot(&account_id).unwrap();

        assert_eq!(snapshot.unpriced_instruments, vec![instrument.id()]);
        assert_eq!(
            portfolio.missing_price_instruments(&venue, Some(&account_id)),
            vec![instrument.id()]
        );
        let _ = portfolio.equity(&venue, Some(&account_id));
        assert_eq!(
            portfolio.missing_price_instruments(&venue, Some(&account_id)),
            vec![instrument.id()]
        );
    }

    portfolio
        .cache()
        .borrow_mut()
        .add_mark_price(MarkPriceUpdate::new(
            instrument.id(),
            Price::from(mark),
            0.into(),
            0.into(),
        ))
        .unwrap();

    let expected = Money::from(if balances_are_cash {
        cash_equity
    } else {
        net_value_equity
    });
    let snapshot = portfolio.build_snapshot(&account_id).unwrap();

    assert!(
        portfolio
            .missing_price_instruments(&venue, Some(&account_id))
            .is_empty()
    );
    assert_eq!(
        portfolio.equity(&venue, Some(&account_id)),
        IndexMap::from([(Currency::USD(), expected)])
    );
    assert_eq!(
        portfolio.equity(&venue, None),
        IndexMap::from([(Currency::USD(), expected)])
    );
    assert_eq!(snapshot.total_equity, vec![expected]);
    assert_eq!(snapshot.unpriced_instruments, Vec::<InstrumentId>::new());
}

// The futures of a paper account, whose cash already held their open profit or loss
#[rstest]
#[case::open_long(&[(OrderSide::Buy, "7478.50")], "464198.47 USD", "464207.22 USD")]
#[case::offsetting_positions_in_a_flat_account(
    &[(OrderSide::Buy, "7472.50"), (OrderSide::Sell, "7474.50")],
    "464188.47 USD",
    "464179.72 USD"
)]
fn test_margin_reported_equity_adds_nothing_for_futures_in_cash_balances(
    mut portfolio: Portfolio,
    #[case] entries: &[(OrderSide, &str)],
    #[case] without_key: &str,
    #[case] with_key: &str,
    #[values(false, true)] balances_are_cash: bool,
) {
    let mut future = futures_contract_es(None, None);
    future.price_increment = Price::from("0.25");
    future.multiplier = Quantity::from(5);
    let instrument = InstrumentAny::FuturesContract(future);
    let account_id = AccountId::new("SIM-001");
    let venue = instrument.id().venue;
    let cash = Money::from(with_key);
    let mut state = get_margin_account(Some(account_id.as_str()));
    state.balances = vec![AccountBalance::new(
        cash,
        Money::zero(Currency::USD()),
        cash,
    )];
    portfolio.update_account(&state.with_info(balances_are_cash.then(cash_balances_info)));

    {
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_instrument(instrument.clone()).unwrap();
        cache
            .add_quote(QuoteTick::new(
                instrument.id(),
                Price::from("7476.75"),
                Price::from("7477.00"),
                Quantity::from("1"),
                Quantity::from("1"),
                0.into(),
                0.into(),
            ))
            .unwrap();

        for (index, (side, entry)) in entries.iter().enumerate() {
            let fill = make_fill_for_account(
                &instrument,
                account_id,
                *side,
                Quantity::from("1"),
                Price::from(*entry),
                PositionId::new(format!("P-{index}")),
            );
            cache
                .add_position(&Position::new(&instrument, fill), OmsType::Hedging)
                .unwrap();
        }
    }

    let expected = Money::from(if balances_are_cash {
        with_key
    } else {
        without_key
    });
    let snapshot = portfolio.build_snapshot(&account_id).unwrap();

    assert_eq!(
        portfolio.equity(&venue, Some(&account_id)),
        IndexMap::from([(Currency::USD(), expected)])
    );
    assert_eq!(snapshot.total_equity, vec![expected]);
    assert_eq!(snapshot.unpriced_instruments, Vec::<InstrumentId>::new());
}

// Cash, stock value, and accrued interest as IB reported them, with no balance for the EUR amount
#[rstest]
fn test_margin_reported_equity_adds_accrued_balances(
    mut portfolio: Portfolio,
    #[values(false, true)] balances_are_cash: bool,
) {
    let instrument = InstrumentAny::Equity(equity_aapl());
    let account_id = AccountId::new("SIM-001");
    let venue = instrument.id().venue;
    let usd_cash = Money::from("464217.02 USD");
    let hkd_cash = Money::from("-4061.33 HKD");
    let mut state = get_margin_account(Some(account_id.as_str()));
    state.balances = vec![
        AccountBalance::new(usd_cash, Money::zero(Currency::USD()), usd_cash),
        AccountBalance::new(hkd_cash, Money::zero(Currency::HKD()), hkd_cash),
    ];
    let accrued = [("USD", "216.75"), ("HKD", "-7.80"), ("EUR", "1.25")];
    let mut info = IndexMap::from([(
        BALANCES_ACCRUED_INFO_KEY.to_string(),
        accrued.into_iter().collect(),
    )]);

    if balances_are_cash {
        info.insert(BALANCES_ARE_CASH_INFO_KEY.to_string(), true.into());
    }
    portfolio.update_account(&state.with_info(Some(Params::new(info))));
    let fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("253976.08"),
        PositionId::new("P-CASH"),
    );
    {
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_instrument(instrument.clone()).unwrap();
        cache
            .add_mark_price(MarkPriceUpdate::new(
                instrument.id(),
                Price::from("253976.08"),
                0.into(),
                0.into(),
            ))
            .unwrap();
        cache
            .add_position(&Position::new(&instrument, fill), OmsType::Hedging)
            .unwrap();
    }

    let expected: IndexMap<Currency, Money> = if balances_are_cash {
        ["718409.85 USD", "-4069.13 HKD", "1.25 EUR"]
            .map(Money::from)
            .map(|money| (money.currency, money))
            .into_iter()
            .collect()
    } else {
        [usd_cash, hkd_cash]
            .map(|money| (money.currency, money))
            .into_iter()
            .collect()
    };
    let snapshot = portfolio.build_snapshot(&account_id).unwrap();
    let account = portfolio
        .cache()
        .borrow()
        .account_owned(&account_id)
        .unwrap();

    assert_eq!(portfolio.equity(&venue, Some(&account_id)), expected);
    assert_eq!(
        snapshot
            .total_equity
            .into_iter()
            .map(|money| (money.currency, money))
            .collect::<IndexMap<_, _>>(),
        expected
    );
    assert_eq!(account.balance_total(Some(Currency::USD())), Some(usd_cash));
    assert_eq!(account.balance_free(Some(Currency::USD())), Some(usd_cash));
}

#[rstest]
#[case::zero_foreign("EUR", "0", dec!(12.5))]
#[case::rounds_to_zero("EUR", "1E-17", dec!(12.5))]
#[case::cached_currency("ZZACCR", "1E-7", dec!(12.5000001))]
fn test_margin_cash_equity_accrual_currency(
    mut portfolio: Portfolio,
    #[case] code: &str,
    #[case] amount: &str,
    #[case] expected: Decimal,
) {
    let account_id = AccountId::new("SIM-001");
    let currency = Currency::new("ZZACCR", 8, 0, "Accrued asset", CurrencyType::Crypto);
    let cash = Money::from_decimal(dec!(12.5), currency).unwrap();
    let state = balance_state(account_id, AccountType::Margin, cash, Some(currency));
    let info = Params::new(IndexMap::from([
        (BALANCES_ARE_CASH_INFO_KEY.to_string(), true.into()),
        (
            BALANCES_ACCRUED_INFO_KEY.to_string(),
            [(code, amount)].into_iter().collect(),
        ),
    ]));
    portfolio.update_account(&state.with_info(Some(info)));

    let equity = portfolio.equity(&account_id.get_issuer(), Some(&account_id));
    let snapshot = portfolio.build_snapshot(&account_id).unwrap();
    let expected = Money::from_decimal(expected, currency).unwrap();

    assert_eq!(Currency::try_from_str(currency.code.as_str()), None);
    assert_eq!(equity, IndexMap::from([(currency, expected)]));
    assert_eq!(snapshot.total_equity, vec![expected]);
    assert_eq!(snapshot.base_currency_equity, Some(expected));
}

// A base currency account whose one total is its net liquidation value, as of the broker
fn equity_balances_state(account_id: AccountId, account_type: AccountType) -> AccountState {
    let info = Params::new(IndexMap::from([(
        BALANCES_ARE_EQUITY_INFO_KEY.to_string(),
        true.into(),
    )]));
    let total = Money::from("500000 USD");
    balance_state(account_id, account_type, total, Some(Currency::USD())).with_info(Some(info))
}

// A stock, a future, an option, a stock in another currency, and a stock with no price
#[rstest]
fn test_equity_of_equity_balances_adds_nothing(
    clock: VirtualClock,
    mut simple_cache: Cache,
    #[values(AccountType::Margin, AccountType::Cash)] account_type: AccountType,
) {
    let account_id = AccountId::new("IB-001");
    let mut sap = equity_aapl();
    sap.id = InstrumentId::from("SAP.XETR");
    sap.currency = Currency::EUR();
    let mut vod = equity_aapl();
    vod.id = InstrumentId::from("VOD.XLON");
    let holdings = [
        (
            InstrumentAny::Equity(equity_aapl()),
            "10",
            "150.00",
            Some("160.00"),
        ),
        (
            InstrumentAny::FuturesContract(futures_contract_es(None, None)),
            "2",
            "5000.00",
            Some("5010.00"),
        ),
        (
            InstrumentAny::OptionContract(option_contract_appl()),
            "100",
            "5.00",
            Some("6.00"),
        ),
        (InstrumentAny::Equity(sap), "10", "100.00", Some("110.00")),
        (InstrumentAny::Equity(vod), "100", "20.00", None),
    ];
    let venues: Vec<Venue> = holdings
        .iter()
        .map(|(instrument, ..)| instrument.id().venue)
        .chain([Venue::new("IB")])
        .collect();
    simple_cache.set_mark_xrate(Currency::EUR(), Currency::USD(), 1.10);

    for (index, (instrument, quantity, entry, mark)) in holdings.into_iter().enumerate() {
        let fill = make_fill_for_account(
            &instrument,
            account_id,
            OrderSide::Buy,
            Quantity::from(quantity),
            Price::from(entry),
            PositionId::new(format!("P-{index}")),
        );
        simple_cache.add_instrument(instrument.clone()).unwrap();

        if let Some(mark) = mark {
            simple_cache
                .add_mark_price(MarkPriceUpdate::new(
                    instrument.id(),
                    Price::from(mark),
                    0.into(),
                    0.into(),
                ))
                .unwrap();
        }
        simple_cache
            .add_position(&Position::new(&instrument, fill), OmsType::Hedging)
            .unwrap();
    }
    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(PortfolioConfig {
            use_mark_xrates: true,
            ..Default::default()
        }),
    );
    portfolio.update_account(&equity_balances_state(account_id, account_type));
    let total = Money::from("500000 USD");

    for venue in venues {
        for account in [None, Some(&account_id)] {
            assert_eq!(
                portfolio.equity(&venue, account),
                IndexMap::from([(Currency::USD(), total)]),
                "{venue} {account:?}",
            );
            assert!(
                portfolio
                    .missing_price_instruments(&venue, account)
                    .is_empty(),
                "{venue} {account:?}",
            );
        }
    }

    let snapshot = portfolio.build_snapshot(&account_id).unwrap();

    assert_eq!(snapshot.total_equity, vec![total]);
    assert_eq!(snapshot.base_currency_equity, Some(total));
    // 100 stock, 20 future, 100 option, and 100 EUR at 1.10
    assert_eq!(snapshot.unrealized_pnls, vec![Money::from("330 USD")]);
    assert_eq!(
        snapshot.unpriced_instruments,
        vec![InstrumentId::from("VOD.XLON")]
    );
}

// A calculated account updates its balances from fills, so its equity values its holdings
#[rstest]
#[case::margin(AccountType::Margin, "500100 USD")]
#[case::cash(AccountType::Cash, "501600 USD")]
fn test_equity_of_a_calculated_account_ignores_the_equity_key(
    mut portfolio: Portfolio,
    #[case] account_type: AccountType,
    #[case] expected: &str,
) {
    let account_id = AccountId::new("IB-001");
    let instrument = InstrumentAny::Equity(equity_aapl());
    let venue = instrument.id().venue;
    portfolio.update_account(&equity_balances_state(account_id, account_type));
    let fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("10"),
        Price::from("150.00"),
        PositionId::new("P-AAPL"),
    );
    {
        let mut cache = portfolio.cache().borrow_mut();
        cache
            .account_mut(&account_id)
            .unwrap()
            .set_calculate_account_state(true);
        cache.add_instrument(instrument.clone()).unwrap();
        cache
            .add_position(&Position::new(&instrument, fill), OmsType::Hedging)
            .unwrap();
        cache
            .add_quote(get_quote_tick(&instrument, 160.00, 160.00, 100.0, 100.0))
            .unwrap();
    }

    assert_eq!(
        portfolio.equity(&venue, Some(&account_id)),
        IndexMap::from([(Currency::USD(), Money::from(expected))])
    );
}

// Neither account is issued under XNAS, and both hold a position there
#[rstest]
fn test_equity_of_a_shared_venue_takes_the_account_whose_balances_are_equity(
    mut portfolio: Portfolio,
) {
    let instrument = InstrumentAny::Equity(equity_aapl());
    let venue = instrument.id().venue;
    let other_account_id = AccountId::new("IB-001");
    let broker_account_id = AccountId::new("IB-002");
    portfolio.update_account(&get_margin_account(Some(other_account_id.as_str())));
    portfolio.update_account(&equity_balances_state(
        broker_account_id,
        AccountType::Margin,
    ));

    for (account_id, position_id) in [(other_account_id, "P-1"), (broker_account_id, "P-2")] {
        add_marked_position(
            &portfolio,
            &instrument,
            account_id,
            (OrderSide::Buy, "1", "150.00"),
            "160.00",
            position_id,
        );
    }

    assert_eq!(
        portfolio.equity(&venue, None),
        IndexMap::from([(Currency::USD(), Money::from("500000 USD"))])
    );
}

// The account venue holds no instrument, as with a broker account over several exchanges
#[rstest]
fn test_equity_cash_balances_count_holdings_on_every_venue(
    mut portfolio: Portfolio,
    #[values(false, true)] priced: bool,
) {
    let account_id = AccountId::new("IB-001");
    let aapl = equity_aapl();
    let mut vod = equity_aapl();
    vod.id = InstrumentId::from("VOD.XLON");
    let cash = Money::from("1000 USD");
    let state = balance_state(account_id, AccountType::Margin, cash, None);
    portfolio.update_account(&state.with_info(Some(cash_balances_info())));

    for (instrument, quantity, price, position_id) in [
        (InstrumentAny::Equity(aapl), "10", "160.00", "P-AAPL"),
        (InstrumentAny::Equity(vod), "100", "20.00", "P-VOD"),
    ] {
        let fill = make_fill_for_account(
            &instrument,
            account_id,
            OrderSide::Buy,
            Quantity::from(quantity),
            Price::from(price),
            PositionId::new(position_id),
        );
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_instrument(instrument.clone()).unwrap();

        if priced || position_id == "P-AAPL" {
            cache
                .add_mark_price(MarkPriceUpdate::new(
                    instrument.id(),
                    Price::from(price),
                    0.into(),
                    0.into(),
                ))
                .unwrap();
        }
        cache
            .add_position(&Position::new(&instrument, fill), OmsType::Hedging)
            .unwrap();
    }

    let expected = Money::from(if priced { "4600 USD" } else { "2600 USD" });
    let unpriced = if priced {
        vec![]
    } else {
        vec![InstrumentId::from("VOD.XLON")]
    };

    for venue in ["IB", "XNAS", "XLON"].map(Venue::new) {
        for account in [None, Some(&account_id)] {
            assert_eq!(
                portfolio.equity(&venue, account),
                IndexMap::from([(Currency::USD(), expected)]),
                "{venue} {account:?}",
            );
            assert_eq!(
                portfolio.missing_price_instruments(&venue, account),
                unpriced,
                "{venue} {account:?}",
            );
        }
    }

    let snapshot = portfolio.build_snapshot(&account_id).unwrap();

    assert_eq!(snapshot.total_equity, vec![expected]);
    assert_eq!(snapshot.unpriced_instruments, unpriced);
}

#[rstest]
fn test_equity_without_the_keys_counts_the_queried_venue(
    mut portfolio: Portfolio,
    #[values(AccountType::Margin, AccountType::Cash)] account_type: AccountType,
) {
    let account_id = AccountId::new("IB-001");
    let mut vod = equity_aapl();
    vod.id = InstrumentId::from("VOD.XLON");
    let cash = Money::from("1000 USD");
    portfolio.update_account(&balance_state(account_id, account_type, cash, None));

    for (instrument, position_id) in [(equity_aapl(), "P-AAPL"), (vod, "P-VOD")] {
        add_marked_position(
            &portfolio,
            &InstrumentAny::Equity(instrument),
            account_id,
            (OrderSide::Buy, "10", "150.00"),
            "160.00",
            position_id,
        );
    }

    // A reported margin account adds the open profit, a cash account the value of the holding
    let (at_account_venue, at_instrument_venue, in_snapshot) =
        if account_type == AccountType::Margin {
            ("1000 USD", "1100 USD", "1200 USD")
        } else {
            ("1000 USD", "2600 USD", "4200 USD")
        };

    for (venue, expected) in [
        ("IB", at_account_venue),
        ("XNAS", at_instrument_venue),
        ("XLON", at_instrument_venue),
    ] {
        assert_eq!(
            portfolio.equity(&Venue::new(venue), Some(&account_id)),
            IndexMap::from([(Currency::USD(), Money::from(expected))]),
            "{venue}",
        );
    }
    assert_eq!(
        portfolio.build_snapshot(&account_id).unwrap().total_equity,
        vec![Money::from(in_snapshot)]
    );
}

// Neither account is issued under XNAS. Without `account_id`, equity takes the account reporting
// cash with the lowest ID, or else the account of the first XNAS position
#[rstest]
// A cash account type adds every account's holdings on the queried venue
#[case::cash(AccountType::Cash, false, "18600 USD")]
#[case::margin_cash_balances(AccountType::Margin, true, "2600 USD")]
// 1000 balance + 10 * (160 - 150) + 100 * (160 - 150), the scope of the queried venue
#[case::margin_net_value(AccountType::Margin, false, "2100 USD")]
fn test_equity_cash_balances_count_only_the_resolved_account(
    mut portfolio: Portfolio,
    #[case] account_type: AccountType,
    #[case] balances_are_cash: bool,
    #[case] expected: &str,
    #[values(["P-1", "P-2"], ["P-2", "P-1"])] position_ids: [&str; 2],
) {
    let instrument = InstrumentAny::Equity(equity_aapl());
    let venue = instrument.id().venue;
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_mark_price(MarkPriceUpdate::new(
            instrument.id(),
            Price::from("160.00"),
            0.into(),
            0.into(),
        ))
        .unwrap();

    for ((account_id, quantity), position_id) in [("IB-001", "10"), ("IB-002", "100")]
        .into_iter()
        .zip(position_ids)
    {
        let account_id = AccountId::new(account_id);
        let cash = Money::from("1000 USD");
        let state = AccountState::new(
            account_id,
            account_type,
            vec![AccountBalance::new(
                cash,
                Money::zero(Currency::USD()),
                cash,
            )],
            vec![],
            true,
            uuid4(),
            0.into(),
            0.into(),
            None,
        );
        portfolio.update_account(&state.with_info(balances_are_cash.then(cash_balances_info)));
        let fill = make_fill_for_account(
            &instrument,
            account_id,
            OrderSide::Buy,
            Quantity::from(quantity),
            Price::from("150.00"),
            PositionId::new(position_id),
        );
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&Position::new(&instrument, fill), OmsType::Hedging)
            .unwrap();
    }

    assert_eq!(
        portfolio.equity(&venue, None),
        IndexMap::from([(Currency::USD(), Money::from(expected))])
    );
}

fn balance_state(
    account_id: AccountId,
    account_type: AccountType,
    total: Money,
    base_currency: Option<Currency>,
) -> AccountState {
    AccountState::new(
        account_id,
        account_type,
        vec![AccountBalance::new(
            total,
            Money::zero(total.currency),
            total,
        )],
        vec![],
        true,
        uuid4(),
        0.into(),
        0.into(),
        base_currency,
    )
}

fn add_marked_position(
    portfolio: &Portfolio,
    instrument: &InstrumentAny,
    account_id: AccountId,
    fill: (OrderSide, &str, &str),
    mark: &str,
    position_id: &str,
) -> Position {
    let (side, quantity, price) = fill;
    let fill = make_fill_for_account(
        instrument,
        account_id,
        side,
        Quantity::from(quantity),
        Price::from(price),
        PositionId::new(position_id),
    );
    let position = Position::new(instrument, fill);
    let mut cache = portfolio.cache().borrow_mut();
    cache.add_instrument(instrument.clone()).unwrap();
    cache
        .add_mark_price(MarkPriceUpdate::new(
            instrument.id(),
            Price::from(mark),
            0.into(),
            0.into(),
        ))
        .unwrap();
    cache.add_position(&position, OmsType::Hedging).unwrap();
    position
}

// The venue keeps the position which the account trading there before has closed
#[rstest]
#[case::account_of_the_venue("XNAS-001", false, true, "1100 USD")]
#[case::flat_account_of_the_venue("XNAS-001", false, false, "1000 USD")]
#[case::account_of_another_issuer("IB-002", false, true, "1100 USD")]
#[case::account_reporting_cash("IB-002", true, true, "2600 USD")]
fn test_equity_ranks_the_venue_account_and_open_positions_over_closed_ones(
    mut portfolio: Portfolio,
    #[case] active: &str,
    #[case] active_reports_cash: bool,
    #[case] active_is_open: bool,
    #[case] expected: &str,
) {
    let instrument = InstrumentAny::Equity(equity_aapl());
    let venue = instrument.id().venue;
    let past_account_id = AccountId::new("IB-001");
    let active_account_id = AccountId::new(active);

    for (account_id, total, reports_cash) in [
        (past_account_id, "5000 USD", true),
        (active_account_id, "1000 USD", active_reports_cash),
    ] {
        let state = balance_state(account_id, AccountType::Margin, Money::from(total), None);
        portfolio.update_account(&state.with_info(reports_cash.then(cash_balances_info)));
    }
    let mut closed = add_marked_position(
        &portfolio,
        &instrument,
        past_account_id,
        (OrderSide::Buy, "10", "150.00"),
        "160.00",
        "P-1",
    );
    closed.apply(&make_fill_for_account(
        &instrument,
        past_account_id,
        OrderSide::Sell,
        Quantity::from("10"),
        Price::from("150.00"),
        PositionId::new("P-1"),
    ));
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&closed)
        .unwrap();

    if active_is_open {
        add_marked_position(
            &portfolio,
            &instrument,
            active_account_id,
            (OrderSide::Buy, "10", "150.00"),
            "160.00",
            "P-2",
        );
    }

    assert_eq!(
        portfolio.equity(&venue, None),
        IndexMap::from([(Currency::USD(), Money::from(expected))])
    );
}

// Kalshi balances have more decimals than the currency
#[rstest]
#[case::cash(AccountType::Cash, None, "0.9501")]
#[case::cash_with_base_currency(AccountType::Cash, Some(Currency::USD()), "0.9501")]
#[case::betting(AccountType::Betting, None, "0.9501")]
// A reported margin account adds the open profit
#[case::margin(AccountType::Margin, None, "0.6501")]
fn test_equity_and_snapshot_keep_the_exact_balance(
    mut portfolio: Portfolio,
    #[case] account_type: AccountType,
    #[case] base_currency: Option<Currency>,
    #[case] equity_with_holding: &str,
    #[values(false, true)] holds_position: bool,
) {
    let instrument = InstrumentAny::Equity(equity_aapl());
    let venue = instrument.id().venue;
    let account_id = AccountId::new("SIM-001");
    let usd =
        |amount: &str| Money::from_decimal_exact(amount.parse().unwrap(), Currency::USD()).unwrap();
    portfolio.update_account(&balance_state(
        account_id,
        account_type,
        usd("0.5501"),
        base_currency,
    ));

    if holds_position {
        add_marked_position(
            &portfolio,
            &instrument,
            account_id,
            (OrderSide::Buy, "1", "0.30"),
            "0.40",
            "P-1",
        );
    }

    let expected = usd(if holds_position {
        equity_with_holding
    } else {
        "0.5501"
    });
    let snapshot = portfolio.build_snapshot(&account_id).unwrap();

    assert_eq!(
        (
            portfolio.equity(&venue, Some(&account_id)),
            snapshot.total_equity,
            snapshot.base_currency_equity,
        ),
        (
            IndexMap::from([(Currency::USD(), expected)]),
            vec![expected],
            base_currency.map(|_| expected),
        )
    );
}

#[rstest]
fn test_margin_cash_equity_rejects_mark_conversion_overflow(
    mut simple_cache: Cache,
    clock: VirtualClock,
) {
    let account_id = AccountId::new("IB-001");
    let eur = Currency::EUR();
    simple_cache.set_mark_xrate(Currency::USD(), eur, 1e20);

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(PortfolioConfig {
            use_mark_xrates: true,
            ..Default::default()
        }),
    );

    let state = balance_state(
        account_id,
        AccountType::Margin,
        Money::from("100 EUR"),
        Some(eur),
    );
    portfolio.update_account(&state.with_info(Some(cash_balances_info())));
    let instrument = InstrumentAny::Equity(equity_aapl());
    add_marked_position(
        &portfolio,
        &instrument,
        account_id,
        (OrderSide::Buy, "1000000", "1000.00"),
        "1000.00",
        "P-AAPL",
    );

    assert!(
        portfolio
            .equity(&instrument.id().venue, Some(&account_id))
            .is_empty()
    );
    assert_eq!(portfolio.build_snapshot(&account_id), None);
}

#[rstest]
fn test_snapshot_keeps_missing_prices_on_unrealized_pnl_overflow(mut portfolio: Portfolio) {
    let account_id = AccountId::new("IB-001");
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));
    let price = (Money::from_raw(MONEY_RAW_MAX / 4 * 3, Currency::USD()).as_decimal() / dec!(100))
        .trunc()
        .to_string();

    for venue in ["XNAS", "XLON"] {
        let mut priced = equity_aapl();
        priced.id = InstrumentId::from(format!("ABC.{venue}").as_str());
        add_marked_position(
            &portfolio,
            &InstrumentAny::Equity(priced),
            account_id,
            (OrderSide::Buy, "100", "1.00"),
            &price,
            &format!("P-{venue}"),
        );
        let mut missing = equity_aapl();
        missing.id = InstrumentId::from(format!("XYZ.{venue}").as_str());
        let instrument = InstrumentAny::Equity(missing);
        let fill = make_fill_for_account(
            &instrument,
            account_id,
            OrderSide::Buy,
            Quantity::from("1"),
            Price::from("1.00"),
            PositionId::new(format!("P-MISS-{venue}")),
        );
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_instrument(instrument.clone()).unwrap();
        cache
            .add_position(&Position::new(&instrument, fill), OmsType::Hedging)
            .unwrap();
    }

    assert_eq!(portfolio.build_snapshot(&account_id), None);

    for venue in ["XNAS", "XLON"] {
        assert_eq!(
            portfolio.missing_price_instruments(&Venue::new(venue), Some(&account_id)),
            vec![InstrumentId::from(format!("XYZ.{venue}").as_str())]
        );
    }
}

#[rstest]
fn test_margin_cash_equity_keeps_native_balance_precision(mut portfolio: Portfolio) {
    let account_id = AccountId::new("SIM-001");
    let usd = Currency::USD();
    let cash = Money::from_raw(MONEY_RAW_MAX - 1, usd);
    let state = balance_state(account_id, AccountType::Margin, cash, None);
    portfolio.update_account(&state.with_info(Some(cash_balances_info())));
    let instrument = InstrumentAny::Equity(equity_aapl());
    add_marked_position(
        &portfolio,
        &instrument,
        account_id,
        (OrderSide::Sell, "1", "1.00"),
        "1.00",
        "P-SHORT",
    );
    let expected = cash - Money::from("1 USD");

    assert_eq!(
        portfolio.equity(&instrument.id().venue, Some(&account_id)),
        IndexMap::from([(usd, expected)])
    );
    assert_eq!(
        portfolio.build_snapshot(&account_id).unwrap().total_equity,
        vec![expected]
    );
}

#[rstest]
#[case::balance_total(Decimal::MAX.to_string())]
#[case::decimal_overflow("79228162514264337593543950336".to_string())]
fn test_margin_equity_rejects_accrued_balance_overflow(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
    #[case] accrued: String,
) {
    let account_id = AccountId::new("SIM-001");

    let info = Params::new(IndexMap::from([
        (BALANCES_ARE_CASH_INFO_KEY.to_string(), true.into()),
        (
            BALANCES_ACCRUED_INFO_KEY.to_string(),
            [("USD", accrued)].into_iter().collect(),
        ),
    ]));

    let state = get_margin_account(Some(account_id.as_str()));
    portfolio.update_account(&state.with_info(Some(info)));
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00000"),
        PositionId::new("P-UNPRICED"),
    );
    let position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    let venue = instrument_audusd.id().venue;

    assert!(portfolio.equity(&venue, Some(&account_id)).is_empty());
    assert_eq!(portfolio.build_snapshot(&account_id), None);
    assert_eq!(
        portfolio.missing_price_instruments(&venue, Some(&account_id)),
        vec![instrument_audusd.id()]
    );
}

#[rstest]
fn test_cash_equity_offsets_short_marks_before_checking_bounds(mut portfolio: Portfolio) {
    let account_id = AccountId::new("SIM-001");
    let cash = Money::from_raw(MONEY_RAW_MAX / 4 * 3, Currency::USD());
    let state = balance_state(account_id, AccountType::Cash, cash, None);
    portfolio.update_account(&state);
    let instrument = InstrumentAny::Equity(equity_aapl());
    let price = cash.as_decimal().to_string();

    for id in ["P-1", "P-2"] {
        add_marked_position(
            &portfolio,
            &instrument,
            account_id,
            (OrderSide::Sell, "1", &price),
            &price,
            id,
        );
    }

    assert_eq!(
        portfolio.equity(&instrument.id().venue, Some(&account_id)),
        IndexMap::from([(Currency::USD(), -cash)])
    );
    assert_eq!(
        portfolio.build_snapshot(&account_id).unwrap().total_equity,
        vec![-cash]
    );
}

#[rstest]
#[case::eur_usdt("EUR/USDT", "1110", "890")]
#[case::btc_usd("BTC/USD", "1110", "890")]
#[case::usdt_usd("USDT/USD", "1110", "890")]
#[case::eur_usd("EUR/USD", "1000", "1000")]
fn test_margin_cash_balances_hold_a_pair_only_when_both_currencies_are_fiat(
    mut portfolio: Portfolio,
    #[case] symbol: &str,
    #[case] long_equity: &str,
    #[case] short_equity: &str,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
) {
    let pair = default_fx_ccy(Symbol::from(symbol), None);
    let currency = pair.quote_currency;
    let instrument = InstrumentAny::CurrencyPair(pair);
    let venue = instrument.id().venue;
    let account_id = AccountId::new("SIM-001");
    let cash = Money::from(format!("1000 {currency}").as_str());
    let state = balance_state(account_id, AccountType::Margin, cash, None);
    portfolio.update_account(&state.with_info(Some(cash_balances_info())));
    add_marked_position(
        &portfolio,
        &instrument,
        account_id,
        (side, "100", "1.00000"),
        "1.10000",
        "P-1",
    );
    let expected = if side == OrderSide::Buy {
        long_equity
    } else {
        short_equity
    };
    let expected = Money::from(format!("{expected} {currency}").as_str());

    assert_eq!(
        portfolio.equity(&venue, Some(&account_id)),
        IndexMap::from([(currency, expected)])
    );
    assert_eq!(
        portfolio.build_snapshot(&account_id).unwrap().total_equity,
        vec![expected]
    );
}

// The account issued by the venue holds nothing, so its equity says nothing about the prices of
// another account's holdings there
#[rstest]
fn test_equity_keeps_missing_prices_of_another_account_on_the_venue(mut portfolio: Portfolio) {
    let instrument = InstrumentAny::Equity(equity_aapl());
    let venue = instrument.id().venue;
    let venue_account_id = AccountId::new("XNAS-001");
    let broker_account_id = AccountId::new("IB-002");

    for account_id in [venue_account_id, broker_account_id] {
        let state = get_margin_account(Some(account_id.as_str()));
        portfolio.update_account(&state.with_info(Some(cash_balances_info())));
    }
    let fill = make_fill_for_account(
        &instrument,
        broker_account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("150.00"),
        PositionId::new("P-BROKER"),
    );
    {
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_instrument(instrument.clone()).unwrap();
        cache
            .add_position(&Position::new(&instrument, fill), OmsType::Hedging)
            .unwrap();
    }
    let _ = portfolio.mark_values(&venue, Some(&broker_account_id));

    let _ = portfolio.equity(&venue, None);

    assert_eq!(
        portfolio.missing_price_instruments(&venue, None),
        vec![instrument.id()]
    );
}

#[rstest]
fn test_equity_of_the_cash_account_keeps_missing_prices_of_another(mut portfolio: Portfolio) {
    let aapl = InstrumentAny::Equity(equity_aapl());
    let mut msft = equity_aapl();
    msft.id = InstrumentId::from("MSFT.XNAS");
    let msft = InstrumentAny::Equity(msft);
    let venue = aapl.id().venue;
    let cash_account_id = AccountId::new("IB-001");
    let other_account_id = AccountId::new("IB-002");

    for (account_id, info, instrument, position_id) in [
        (cash_account_id, Some(cash_balances_info()), &aapl, "P-AAPL"),
        (other_account_id, None, &msft, "P-MSFT"),
    ] {
        let state = get_margin_account(Some(account_id.as_str()));
        portfolio.update_account(&state.with_info(info));
        let fill = make_fill_for_account(
            instrument,
            account_id,
            OrderSide::Buy,
            Quantity::from("1"),
            Price::from("150.00"),
            PositionId::new(position_id),
        );
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_instrument(instrument.clone()).unwrap();
        cache
            .add_position(&Position::new(instrument, fill), OmsType::Hedging)
            .unwrap();
    }
    let _ = portfolio.mark_values(&venue, None);

    let _ = portfolio.equity(&venue, None);

    assert_eq!(
        portfolio.missing_price_instruments(&venue, None),
        vec![aapl.id(), msft.id()]
    );
    assert_eq!(
        portfolio.missing_price_instruments(&venue, Some(&cash_account_id)),
        vec![aapl.id()]
    );
    assert!(
        portfolio
            .missing_price_instruments(&venue, Some(&other_account_id))
            .is_empty()
    );
}

// Only equity values the holdings of other venues, so other queries on the venue keep them flagged,
// which also keeps the warning from repeating on the next equity query
#[rstest]
fn test_venue_queries_keep_unpriced_holdings_of_other_venues(
    mut portfolio: Portfolio,
    // The account venue holds no instrument, XNAS holds one that is priced
    #[values("IB", "XNAS")] venue: &str,
    #[values(false, true)] scoped: bool,
) {
    let account_id = AccountId::new("IB-001");
    let account = scoped.then_some(&account_id);
    let venue = Venue::new(venue);
    let aapl = InstrumentAny::Equity(equity_aapl());
    let mut vod = equity_aapl();
    vod.id = InstrumentId::from("VOD.XLON");
    let vod = InstrumentAny::Equity(vod);
    let state = get_margin_account(Some(account_id.as_str()));
    portfolio.update_account(&state.with_info(Some(cash_balances_info())));

    for (instrument, position_id) in [(&aapl, "P-AAPL"), (&vod, "P-VOD")] {
        let fill = make_fill_for_account(
            instrument,
            account_id,
            OrderSide::Buy,
            Quantity::from("1"),
            Price::from("150.00"),
            PositionId::new(position_id),
        );
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_instrument(instrument.clone()).unwrap();
        cache
            .add_position(&Position::new(instrument, fill), OmsType::Hedging)
            .unwrap();
    }
    portfolio
        .cache()
        .borrow_mut()
        .add_mark_price(MarkPriceUpdate::new(
            aapl.id(),
            Price::from("160.00"),
            0.into(),
            0.into(),
        ))
        .unwrap();

    let _ = portfolio.equity(&venue, account);
    let _ = portfolio.mark_values(&venue, account);
    let after_marks = portfolio.missing_price_instruments(&venue, account);
    let _ = portfolio.build_snapshot(&account_id).unwrap();
    let after_snapshot = portfolio.missing_price_instruments(&venue, account);
    portfolio
        .cache()
        .borrow_mut()
        .add_mark_price(MarkPriceUpdate::new(
            vod.id(),
            Price::from("150.00"),
            0.into(),
            0.into(),
        ))
        .unwrap();
    let _ = portfolio.equity(&venue, account);

    assert_eq!(after_marks, vec![vod.id()]);
    assert_eq!(after_snapshot, vec![vod.id()]);
    assert!(
        portfolio
            .missing_price_instruments(&venue, account)
            .is_empty()
    );
}

#[rstest]
#[case::unmarked(None)]
#[case::equity(equity_balances_state(AccountId::new("IB-001"), AccountType::Margin).info)]
fn test_equity_clears_cross_venue_missing_prices_when_cash_reporting_ends(
    mut portfolio: Portfolio,
    #[case] info: Option<Params>,
    #[values(false, true)] scoped: bool,
) {
    let account_id = AccountId::new("IB-001");
    let venue = account_id.get_issuer();
    let account = scoped.then_some(&account_id);
    let state = get_margin_account(Some(account_id.as_str()));
    portfolio.update_account(&state.with_info(Some(cash_balances_info())));
    let instrument = InstrumentAny::Equity(equity_aapl());
    let fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("150.00"),
        PositionId::new("P-AAPL"),
    );

    {
        let mut cache = portfolio.cache().borrow_mut();
        cache.add_instrument(instrument.clone()).unwrap();
        cache
            .add_position(&Position::new(&instrument, fill), OmsType::Hedging)
            .unwrap();
    }

    let _ = portfolio.equity(&venue, account);
    assert_eq!(
        portfolio.missing_price_instruments(&venue, account),
        vec![instrument.id()]
    );

    let mut state = get_margin_account(Some(account_id.as_str()));
    state.event_id = UUID4::new();
    portfolio.update_account(&state.with_info(info));
    let _ = portfolio.equity(&venue, account);

    assert!(portfolio.missing_price_instruments(&venue, None).is_empty());
}

#[rstest]
fn test_cash_equity_clears_flat_venue_with_other_venues_open(
    mut portfolio: Portfolio,
    instrument_audusd: InstrumentAny,
) {
    let account_id = AccountId::new("IB-001");
    let state = get_margin_account(Some(account_id.as_str()));
    portfolio.update_account(&state.with_info(Some(cash_balances_info())));
    let instrument = InstrumentAny::Equity(equity_aapl());
    add_marked_position(
        &portfolio,
        &instrument,
        account_id,
        (OrderSide::Buy, "1", "150.00"),
        "160.00",
        "P-AAPL",
    );
    let venue = instrument_audusd.id().venue;
    let fill = make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("1.00000"),
        PositionId::new("P-FLAT"),
    );
    let mut position = Position::new(&instrument_audusd, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    let _ = portfolio.mark_values(&venue, None);
    assert_eq!(
        portfolio.missing_price_instruments(&venue, None),
        vec![instrument_audusd.id()]
    );

    position.apply(&make_fill_for_account(
        &instrument_audusd,
        account_id,
        OrderSide::Sell,
        Quantity::from("1"),
        Price::from("1.00000"),
        position.id,
    ));
    portfolio
        .cache()
        .borrow_mut()
        .update_position(&position)
        .unwrap();
    let _ = portfolio.equity(&venue, None);

    assert!(portfolio.missing_price_instruments(&venue, None).is_empty());
}

#[rstest]
// The venue issues both accounts, so the one reporting cash is taken for its open position, or the
// calculated one alone, which goes first as the account of the venue
#[case::venue_issues_both("XNAS-001", "7400 USD")]
// 9000 balance + 100 * (160 - 150) + 40 * (160 - 155): the other account adds its open profit only
#[case::venue_issues_the_calculated_one("IB-001", "10200 USD")]
fn test_margin_equity_mixes_cash_balances_and_calculated_accounts(
    mut portfolio: Portfolio,
    #[case] cash_account: &str,
    #[case] venue_equity: &str,
    #[values(("P-1", "P-2"), ("P-2", "P-1"))] position_ids: (&str, &str),
) {
    let instrument = InstrumentAny::Equity(equity_aapl());
    let venue = instrument.id().venue;
    let cash_account_id = AccountId::new(cash_account);
    let calculated_account_id = AccountId::new("XNAS-002");
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_mark_price(MarkPriceUpdate::new(
            instrument.id(),
            Price::from("160.00"),
            0.into(),
            0.into(),
        ))
        .unwrap();

    for (account_id, cash, info, quantity, entry, position_id) in [
        (
            cash_account_id,
            "1000 USD",
            Some(cash_balances_info()),
            "40",
            "155.00",
            position_ids.0,
        ),
        (
            calculated_account_id,
            "9000 USD",
            None,
            "100",
            "150.00",
            position_ids.1,
        ),
    ] {
        let cash = Money::from(cash);
        let mut state = get_margin_account(Some(account_id.as_str()));
        state.balances = vec![AccountBalance::new(
            cash,
            Money::zero(Currency::USD()),
            cash,
        )];
        portfolio.update_account(&state.with_info(info));
        let fill = make_fill_for_account(
            &instrument,
            account_id,
            OrderSide::Buy,
            Quantity::from(quantity),
            Price::from(entry),
            PositionId::new(position_id),
        );
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&Position::new(&instrument, fill), OmsType::Hedging)
            .unwrap();
    }
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&calculated_account_id)
        .unwrap()
        .set_calculate_account_state(true);

    // 1000 cash + 40 * 160
    assert_eq!(
        portfolio.equity(&venue, Some(&cash_account_id))[&Currency::USD()],
        Money::from("7400 USD")
    );
    // 9000 balance + 100 * (160 - 150)
    assert_eq!(
        portfolio.equity(&venue, Some(&calculated_account_id))[&Currency::USD()],
        Money::from("10000 USD")
    );
    assert_eq!(
        portfolio.equity(&venue, None)[&Currency::USD()],
        Money::from(venue_equity)
    );
}

#[rstest]
#[case::binary(
    InstrumentAny::BinaryOption(binary_option()),
    "0.500",
    "0.600",
    "USDC",
    "10000",
    ("9950", "10", "10010")
)]
#[case::inverse_option({ let mut i = crypto_option_btc_deribit(3, 1, Price::from("0.001"), Quantity::from("0.1")); i.is_inverse = true; InstrumentAny::CryptoOption(i) }, "0.050", "0.060", "BTC", "10", ("5", "1", "11"))]
#[case::future(
    InstrumentAny::FuturesContract(futures_contract_es(None, None)),
    "5.00",
    "6.00",
    "USD",
    "10000",
    ("10000", "100", "10100")
)]
#[case::perpetual(
    InstrumentAny::CryptoPerpetual(ethusd_bybit()),
    "5.00",
    "10.00",
    "ETH",
    "10",
    ("10", "10", "20")
)]
fn test_margin_equity_instrument_valuation(
    mut portfolio: Portfolio,
    #[case] instrument: InstrumentAny,
    #[case] entry: &str,
    #[case] mark: &str,
    #[case] currency: &str,
    #[case] initial: &str,
    #[case] expected: (&str, &str, &str),
) {
    let (cash, pnl, equity) = expected;
    let account_id = AccountId::new(format!("{}-001", instrument.id().venue));
    let currency = Currency::from(currency);
    let money = |amount: &str| {
        Money::from_decimal(Decimal::from_str_exact(amount).unwrap(), currency).unwrap()
    };

    let mut state = get_margin_account(Some(account_id.as_str()));
    state.balances = vec![AccountBalance::new(
        money(initial),
        Money::zero(currency),
        money(initial),
    )];
    portfolio.update_account(&state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_mark_price(MarkPriceUpdate::new(
            instrument.id(),
            Price::from(mark),
            0.into(),
            0.into(),
        ))
        .unwrap();
    let fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("100"),
        Price::from(entry),
        PositionId::new("P-CLASS"),
    );
    portfolio.update_order(&OrderEventAny::Filled(fill.clone()));
    let position = Position::new(&instrument, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));
    let snapshot = portfolio.build_snapshot(&account_id).unwrap();
    assert_eq!(
        portfolio
            .cache()
            .borrow()
            .account(&account_id)
            .unwrap()
            .balance_total(Some(currency)),
        Some(money(cash))
    );
    assert_eq!(snapshot.unrealized_pnls, vec![money(pnl)]);
    assert_eq!(snapshot.total_equity, vec![money(equity)]);
    assert_eq!(
        portfolio.equity(&instrument.id().venue, Some(&account_id))[&currency],
        money(equity)
    );
    assert_eq!(
        portfolio.equity(&instrument.id().venue, None)[&currency],
        money(equity)
    );
}

#[rstest]
fn test_margin_option_equity_reduction_and_closure(mut portfolio: Portfolio) {
    let instrument = InstrumentAny::OptionContract(option_contract_appl());
    let account_id = AccountId::new("OPRA-001");
    let mut state = get_margin_account(Some(account_id.as_str()));
    state.balances = vec![AccountBalance::new(
        Money::from("10000 USD"),
        Money::from("0 USD"),
        Money::from("10000 USD"),
    )];
    portfolio.update_account(&state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_mark_price(MarkPriceUpdate::new(
            instrument.id(),
            Price::from("6.00"),
            0.into(),
            0.into(),
        ))
        .unwrap();
    let fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("100"),
        Price::from("5.00"),
        PositionId::new("P-REDUCE"),
    );
    portfolio.update_order(&OrderEventAny::Filled(fill.clone()));
    let mut position = Position::new(&instrument, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));

    for (quantity, cash, pnl) in [("40", "9740 USD", "60 USD"), ("60", "10100 USD", "0 USD")] {
        let fill = make_fill_for_account(
            &instrument,
            account_id,
            OrderSide::Sell,
            Quantity::from(quantity),
            Price::from("6.00"),
            position.id,
        );
        portfolio.update_order(&OrderEventAny::Filled(fill.clone()));
        position.apply(&fill);
        portfolio
            .cache()
            .borrow_mut()
            .update_position(&position)
            .unwrap();

        let event = if position.is_open() {
            PositionEvent::PositionChanged(get_changed_position(&position))
        } else {
            PositionEvent::PositionClosed(get_close_position(&position))
        };

        portfolio.update_position(&event);
        let snapshot = portfolio.build_snapshot(&account_id).unwrap();
        assert_eq!(usd_balance_total(&portfolio, account_id), Money::from(cash));
        assert_eq!(
            snapshot.unrealized_pnls,
            if position.is_open() {
                vec![Money::from(pnl)]
            } else {
                vec![]
            }
        );
        assert_eq!(snapshot.total_equity, vec![Money::from("10100 USD")]);
        assert_eq!(
            portfolio.equity(&instrument.id().venue, Some(&account_id))[&Currency::USD()],
            Money::from("10100 USD")
        );
        assert_eq!(
            portfolio.equity(&instrument.id().venue, None)[&Currency::USD()],
            Money::from("10100 USD")
        );
    }
}

#[rstest]
fn test_margin_equity_mixed_positions_and_account_isolation(mut portfolio: Portfolio) {
    let mut option = option_contract_appl();
    option.id = InstrumentId::from("AAPL211217C00150000.SIM");
    let option = InstrumentAny::OptionContract(option);
    let mut future = futures_contract_es(None, None);
    future.id = InstrumentId::from("ESM4.SIM");
    let future = InstrumentAny::FuturesContract(future);
    let venue = Venue::new("SIM");

    for instrument in [&option, &future] {
        portfolio
            .cache()
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        portfolio
            .cache()
            .borrow_mut()
            .add_mark_price(MarkPriceUpdate::new(
                instrument.id(),
                if instrument.instrument_class().is_premium_based() {
                    Price::from("6.00")
                } else {
                    Price::from("22.00")
                },
                0.into(),
                0.into(),
            ))
            .unwrap();
    }

    for (account_id, side, quantity, expected_cash, expected_equity, expected_pnl) in [
        (
            AccountId::new("SIM-001"),
            OrderSide::Buy,
            "100",
            "9500 USD",
            "10104 USD",
            "104 USD",
        ),
        (
            AccountId::new("SIM-002"),
            OrderSide::Sell,
            "20",
            "10100 USD",
            "9974 USD",
            "-26 USD",
        ),
    ] {
        let mut state = get_margin_account(Some(account_id.as_str()));
        state.balances = vec![AccountBalance::new(
            Money::from("10000 USD"),
            Money::from("0 USD"),
            Money::from("10000 USD"),
        )];
        portfolio.update_account(&state);
        portfolio
            .cache()
            .borrow_mut()
            .account_mut(&account_id)
            .unwrap()
            .set_calculate_account_state(true);

        for instrument in [&option, &future] {
            let fill = make_fill_for_account(
                instrument,
                account_id,
                side,
                if instrument.instrument_class().is_premium_based() {
                    Quantity::from(quantity)
                } else if side == OrderSide::Buy {
                    Quantity::from("2")
                } else {
                    Quantity::from("3")
                },
                if instrument.instrument_class().is_premium_based() {
                    Price::from("5.00")
                } else {
                    Price::from("20.00")
                },
                PositionId::new(format!("P-{account_id}-{}", instrument.instrument_class())),
            );

            portfolio.update_order(&OrderEventAny::Filled(fill.clone()));
            let position = Position::new(instrument, fill);
            portfolio
                .cache()
                .borrow_mut()
                .add_position(&position, OmsType::Hedging)
                .unwrap();
            portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));
        }

        let snapshot = portfolio.build_snapshot(&account_id).unwrap();
        assert_eq!(
            usd_balance_total(&portfolio, account_id),
            Money::from(expected_cash)
        );
        assert_eq!(snapshot.unrealized_pnls, vec![Money::from(expected_pnl)]);
        assert_eq!(snapshot.total_equity, vec![Money::from(expected_equity)]);
        assert_eq!(
            portfolio.equity(&venue, Some(&account_id))[&Currency::USD()],
            Money::from(expected_equity)
        );
    }

    assert_eq!(
        portfolio.equity(&venue, Some(&AccountId::new("SIM-001")))[&Currency::USD()],
        Money::from("10104 USD")
    );
    // Venue queries retain the selected account balance and include all venue positions
    assert_eq!(
        portfolio.equity(&venue, None)[&Currency::USD()],
        Money::from("9978 USD")
    );
}

#[rstest]
fn test_margin_option_equity_missing_and_stale_prices(mut portfolio: Portfolio) {
    let instrument = InstrumentAny::OptionContract(option_contract_appl());
    let account_id = AccountId::new("OPRA-001");
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    let fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("5.00"),
        PositionId::new("P-UNPRICED-OPTION"),
    );
    let position = Position::new(&instrument, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    let venue = instrument.id().venue;
    let unpriced = portfolio.build_snapshot(&account_id).unwrap();
    assert_eq!(unpriced.unpriced_instruments, vec![instrument.id()]);
    assert_eq!(
        portfolio.equity(&venue, Some(&account_id))[&Currency::USD()],
        Money::from("10 USD")
    );
    assert_eq!(
        portfolio.missing_price_instruments(&venue, Some(&account_id)),
        vec![instrument.id()]
    );
    let quote = get_quote_tick(&instrument, 6.0, 6.0, 1.0, 1.0);
    portfolio.cache().borrow_mut().add_quote(quote).unwrap();
    let current = portfolio.build_snapshot(&account_id).unwrap();
    set_quote(&mut portfolio, &instrument, 0.0, 0.0, "0");
    let stale = portfolio.build_snapshot(&account_id).unwrap();
    assert_eq!(current.total_equity, stale.total_equity);
    assert_eq!(
        portfolio.equity(&venue, Some(&account_id))[&Currency::USD()],
        Money::from("16 USD")
    );
    assert_eq!(stale.stale_instruments, vec![instrument.id()]);
    assert!(stale.is_stale);
    assert!(stale.unpriced_instruments.is_empty());
    assert!(
        portfolio
            .missing_price_instruments(&venue, Some(&account_id))
            .is_empty()
    );
}

#[rstest]
fn test_margin_option_equity_samples_automatically(simple_cache: Cache, clock: VirtualClock) {
    let test_clock = Rc::new(RefCell::new(clock));
    let clock = Rc::clone(&test_clock) as Rc<RefCell<dyn Clock>>;
    let mut portfolio = Portfolio::new(clock, Rc::new(RefCell::new(simple_cache)), None);
    let account_id = AccountId::new("OPRA-001");
    let mut state = get_margin_account(Some(account_id.as_str()));
    state.balances = vec![AccountBalance::new(
        Money::from("9500 USD"),
        Money::from("0 USD"),
        Money::from("9500 USD"),
    )];
    portfolio.update_account(&state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);
    let instrument = InstrumentAny::OptionContract(option_contract_appl());
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_mark_price(MarkPriceUpdate::new(
            instrument.id(),
            Price::from("6.00"),
            0.into(),
            0.into(),
        ))
        .unwrap();
    let fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("100"),
        Price::from("5.00"),
        PositionId::new("P-AUTO-OPTION"),
    );
    let position = Position::new(&instrument, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));
    let events = test_clock
        .borrow_mut()
        .advance_time(UnixNanos::from(NANOSECONDS_IN_DAY), true);
    let handlers = test_clock.borrow().match_handlers(events);
    for handler in handlers {
        match handler.callback {
            TimeEventCallback::RustLocal(callback) => {
                callback(handler.event);
            }
            _ => panic!("expected RustLocal callback"),
        }
    }

    let snapshots = portfolio.snapshots(&account_id);
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[1].total_equity, vec![Money::from("10100 USD")]);
    assert_eq!(snapshots[1].unrealized_pnls, vec![Money::from("100 USD")]);
    assert_eq!(snapshots[1].ts_event, UnixNanos::from(NANOSECONDS_IN_DAY));
}

#[rstest]
fn test_margin_option_spread_legs_value_once(mut portfolio: Portfolio) {
    let spread = InstrumentAny::OptionSpread(option_spread());
    let account_id = AccountId::new("GLBX-001");
    portfolio.update_account(&get_margin_account(Some(account_id.as_str())));
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(spread.clone())
        .unwrap();
    let combo = make_fill_for_account(
        &spread,
        account_id,
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("2.00"),
        PositionId::new("P-COMBO"),
    );
    portfolio.update_order(&OrderEventAny::Filled(combo));

    for (name, side, entry, mark) in [
        ("LEG1", OrderSide::Buy, "5.00", "6.00"),
        ("LEG2", OrderSide::Sell, "3.00", "3.50"),
    ] {
        let mut leg = option_contract_appl();
        leg.id = InstrumentId::new(Symbol::from(name), spread.id().venue);
        let instrument = InstrumentAny::OptionContract(leg);
        portfolio
            .cache()
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        portfolio
            .cache()
            .borrow_mut()
            .add_mark_price(MarkPriceUpdate::new(
                instrument.id(),
                Price::from(mark),
                0.into(),
                0.into(),
            ))
            .unwrap();
        let fill = make_fill_for_account(
            &instrument,
            account_id,
            side,
            Quantity::from("1"),
            Price::from(entry),
            PositionId::new(name),
        );
        portfolio.update_order(&OrderEventAny::Filled(fill.clone()));
        let position = Position::new(&instrument, fill);
        portfolio
            .cache()
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
        portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));
    }

    let snapshot = portfolio.build_snapshot(&account_id).unwrap();
    assert_eq!(
        usd_balance_total(&portfolio, account_id),
        Money::from("8 USD")
    );
    assert_eq!(snapshot.unrealized_pnls, vec![Money::from("0.50 USD")]);
    assert_eq!(
        portfolio.equity(&spread.id().venue, Some(&account_id))[&Currency::USD()],
        Money::from("10.50 USD")
    );
    assert_eq!(
        snapshot
            .total_equity
            .iter()
            .find(|m| m.currency == Currency::USD()),
        Some(&Money::from("10.50 USD"))
    );
    assert!(
        portfolio
            .cache()
            .borrow()
            .positions_open(None, Some(&spread.id()), None, None, None)
            .is_empty()
    );
}

#[rstest]
fn test_margin_option_equity_converts_and_carries_exchange_rate(
    simple_cache: Cache,
    clock: VirtualClock,
) {
    let config = PortfolioConfig::builder()
        .use_mark_xrates(true)
        .build()
        .unwrap();

    let mut portfolio = Portfolio::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(simple_cache)),
        Some(config),
    );
    let account_id = AccountId::new("OPRA-001");
    let mut state = get_margin_account(Some(account_id.as_str()));
    state.base_currency = Some(Currency::EUR());
    state.balances = vec![AccountBalance::new(
        Money::from("10000 EUR"),
        Money::from("0 EUR"),
        Money::from("10000 EUR"),
    )];
    portfolio.update_account(&state);
    portfolio
        .cache()
        .borrow_mut()
        .account_mut(&account_id)
        .unwrap()
        .set_calculate_account_state(true);
    let instrument = InstrumentAny::OptionContract(option_contract_appl());
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    let fx = InstrumentAny::CurrencyPair(default_fx_ccy(
        Symbol::from("USD/EUR"),
        Some(instrument.id().venue),
    ));
    portfolio
        .cache()
        .borrow_mut()
        .add_instrument(fx.clone())
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .add_quote(QuoteTick::new(
            fx.id(),
            Price::from("0.90000"),
            Price::from("0.90000"),
            Quantity::from("1"),
            Quantity::from("1"),
            0.into(),
            0.into(),
        ))
        .unwrap();
    portfolio
        .cache()
        .borrow_mut()
        .set_mark_xrate(Currency::USD(), Currency::EUR(), 0.9);
    portfolio
        .cache()
        .borrow_mut()
        .add_mark_price(MarkPriceUpdate::new(
            instrument.id(),
            Price::from("6.00"),
            0.into(),
            0.into(),
        ))
        .unwrap();
    let fill = make_fill_for_account(
        &instrument,
        account_id,
        OrderSide::Buy,
        Quantity::from("100"),
        Price::from("5.00"),
        PositionId::new("P-OPTION-FX"),
    );
    portfolio.update_order(&OrderEventAny::Filled(fill.clone()));
    let position = Position::new(&instrument, fill);
    portfolio
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    portfolio.update_position(&PositionEvent::PositionOpened(get_open_position(&position)));
    let current = portfolio.build_snapshot(&account_id).unwrap();
    portfolio.cache().borrow_mut().clear_mark_xrates();
    portfolio.cache().borrow_mut().purge_instrument(fx.id());
    let stale = portfolio.build_snapshot(&account_id).unwrap();
    assert_eq!(
        portfolio
            .cache()
            .borrow()
            .account(&account_id)
            .unwrap()
            .balance_total(Some(Currency::EUR())),
        Some(Money::from("9550 EUR"))
    );
    assert_eq!(current.total_equity, vec![Money::from("10090 EUR")]);
    assert_eq!(current.base_currency_equity, Some(Money::from("10090 EUR")));
    assert_eq!(current.unrealized_pnls, vec![Money::from("90 EUR")]);
    assert!(!current.is_stale);
    assert_eq!(stale.total_equity, current.total_equity);
    assert_eq!(stale.base_currency_equity, current.base_currency_equity);
    assert_eq!(stale.unrealized_pnls, current.unrealized_pnls);
    assert!(stale.is_stale);
    assert_eq!(stale.stale_currencies, vec![Currency::USD()]);
    assert!(stale.unpriced_instruments.is_empty());
    assert_eq!(
        portfolio.equity(&instrument.id().venue, Some(&account_id)),
        IndexMap::from([(Currency::EUR(), Money::from("10090 EUR"))])
    );
    assert_eq!(
        portfolio.equity(&instrument.id().venue, None),
        IndexMap::from([(Currency::EUR(), Money::from("10090 EUR"))])
    );
}
