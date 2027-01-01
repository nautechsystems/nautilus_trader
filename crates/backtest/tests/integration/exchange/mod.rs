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

mod accounting;
mod commands;
mod contingent;
mod funding;
mod liquidation;
mod market_data;
mod modules;

use std::{cell::RefCell, rc::Rc};

use nautilus_backtest::{
    config::SimulatedVenueConfig, exchange::SimulatedExchange,
    execution_client::BacktestExecutionClient,
};
use nautilus_common::{
    cache::Cache,
    clock::VirtualClock,
    messages::execution::{SubmitOrder, TradingCommand},
    msgbus::{
        self, MessagingSwitchboard,
        stubs::{TypedIntoMessageSavingHandler, get_typed_into_message_saving_handler},
        typed_handler::TypedIntoHandler,
    },
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_execution::{
    matching_engine::config::{OrderMatchingEngineConfig, OrderPriorityResetPolicy},
    models::fee::{FeeModelAny, MakerTakerFeeModel},
};
use nautilus_model::{
    accounts::{AccountAny, CashAccount, MarginAccount},
    data::QuoteTick,
    enums::{AccountType, BookType, OmsType, OrderSide, OrderType},
    events::{AccountState, OrderEventAny},
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId, TraderId, Venue,
    },
    instruments::{CurrencyPair, Instrument, InstrumentAny, stubs::audusd_sim},
    orders::{Order, OrderAny, OrderTestBuilder, stubs::TestOrderEventStubs},
    position::Position,
    stubs::TestDefault,
    types::{AccountBalance, Currency, Money, Price, Quantity},
};
use rstest::rstest;
use rust_decimal::Decimal;

pub(super) fn get_exchange(
    venue: Venue,
    account_type: AccountType,
    book_type: BookType,
    cache: Option<Rc<RefCell<Cache>>>,
) -> Rc<RefCell<SimulatedExchange>> {
    get_exchange_with_oms(venue, OmsType::Netting, account_type, book_type, cache)
}

pub(super) fn get_exchange_with_oms(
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
    );

    exchange
        .borrow_mut()
        .register_client(Rc::new(execution_client));

    exchange
}

pub(super) fn create_submit_order_command(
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

pub(super) fn register_order_event_saving_handler() -> TypedIntoMessageSavingHandler<OrderEventAny>
{
    let (handler, saving_handler) = get_typed_into_message_saving_handler::<OrderEventAny>(None);
    msgbus::register_order_event_endpoint(MessagingSwitchboard::exec_engine_process(), handler);
    saving_handler
}

pub(super) fn build_exchange_with_options(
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
        .frozen_account(frozen_account)
        .allow_cash_borrowing(allow_cash_borrowing)
        .build()
        .unwrap();

    let exchange = Rc::new(RefCell::new(
        SimulatedExchange::new(config, cache.clone(), clock).unwrap(),
    ));

    let exec_client = BacktestExecutionClient::new(
        TraderId::test_default(),
        AccountId::from(format!("{venue}-001").as_str()),
        &exchange,
        cache,
        Rc::new(RefCell::new(VirtualClock::new())),
        None,
    );

    exchange.borrow_mut().register_client(Rc::new(exec_client));
    exchange
}

pub(super) fn pre_populate_margin_account(cache: &mut Cache, account_id: &str) {
    pre_populate_margin_account_with_balance(cache, account_id, Money::from("1000 USD"));
}

pub(super) fn pre_populate_margin_account_with_balance(
    cache: &mut Cache,
    account_id: &str,
    balance: Money,
) {
    let zero = Money::zero(balance.currency);

    let account = MarginAccount::new(
        AccountState::new(
            AccountId::from(account_id),
            AccountType::Margin,
            vec![AccountBalance::new(balance, zero, balance)],
            vec![],
            false,
            UUID4::default(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        ),
        false,
    );

    cache.add_account(AccountAny::Margin(account)).unwrap();
}

pub(super) fn pre_populate_cash_account(cache: &mut Cache, account_id: &str) {
    let account = CashAccount::new(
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

    cache.add_account(AccountAny::Cash(account)).unwrap();
}

pub(super) fn get_exchange_with_config(
    config: SimulatedVenueConfig,
) -> Rc<RefCell<SimulatedExchange>> {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let exchange = Rc::new(RefCell::new(
        SimulatedExchange::new(config, cache.clone(), clock).unwrap(),
    ));

    let execution_client = BacktestExecutionClient::new(
        TraderId::test_default(),
        AccountId::test_default(),
        &exchange,
        cache,
        Rc::new(RefCell::new(VirtualClock::new())),
        None,
    );

    exchange
        .borrow_mut()
        .register_client(Rc::new(execution_client));
    exchange
}

pub(super) fn capture_order_events(
    cache: Rc<RefCell<Cache>>,
    deferred: bool,
) -> Rc<RefCell<Vec<OrderEventAny>>> {
    let events = Rc::new(RefCell::new(Vec::new()));
    let captured = Rc::clone(&events);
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

pub(super) fn add_fx_position(
    cache: &mut Cache,
    instrument: &InstrumentAny,
    trade_id: &str,
    quantity: &str,
    price: &str,
) {
    add_fx_position_with_side(cache, instrument, trade_id, OrderSide::Buy, quantity, price);
}

pub(super) fn add_fx_position_with_side(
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

pub(super) fn add_fx_quote(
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

#[rstest]
#[case::bit_0(0, OrderPriorityResetPolicy::PriceChange, 0, None)]
#[case::bit_1(1, OrderPriorityResetPolicy::AnyModify, 7, Some(7))]
#[case::bit_2(2, OrderPriorityResetPolicy::PriceChange, 0, None)]
#[case::bit_3(3, OrderPriorityResetPolicy::AnyModify, 7, Some(7))]
fn test_add_instrument_maps_venue_config_to_matching_engine(
    audusd_sim: CurrencyPair,
    #[case] bit: u8,
    #[case] order_priority_reset_policy: OrderPriorityResetPolicy,
    #[case] price_protection_points: u32,
    #[case] expected_price_protection_points: Option<u32>,
) {
    // Numbering the flags makes each pair differ in at least one case
    let flag = |number: u8| (number >> bit) & 1 == 1;
    let config = SimulatedVenueConfig::builder()
        .venue(Venue::new("SIM"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1000 USD")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .bar_execution(flag(1))
        .bar_adaptive_high_low_ordering(flag(2))
        .trade_execution(flag(3))
        .liquidity_consumption(flag(4))
        .reject_stop_orders(flag(5))
        .support_gtd_orders(flag(6))
        .support_contingent_orders(flag(7))
        .use_position_ids(flag(8))
        .use_random_ids(flag(9))
        .use_reduce_only(flag(10))
        .use_market_order_acks(flag(11))
        .queue_position(flag(12))
        .order_priority_reset_policy(order_priority_reset_policy)
        .oto_full_trigger(flag(13))
        .defer_option_settlement(flag(14))
        .price_protection_points(price_protection_points)
        .build()
        .unwrap();
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut exchange = SimulatedExchange::new(config, cache, clock).unwrap();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    exchange.add_instrument(instrument.clone()).unwrap();
    let expected = OrderMatchingEngineConfig::builder()
        .bar_execution(flag(1))
        .bar_adaptive_high_low_ordering(flag(2))
        .trade_execution(flag(3))
        .liquidity_consumption(flag(4))
        .reject_stop_orders(flag(5))
        .support_gtd_orders(flag(6))
        .support_contingent_orders(flag(7))
        .use_position_ids(flag(8))
        .use_random_ids(flag(9))
        .use_reduce_only(flag(10))
        .use_market_order_acks(flag(11))
        .queue_position(flag(12))
        .order_priority_reset_policy(order_priority_reset_policy)
        .oto_full_trigger(flag(13))
        .defer_option_settlement(flag(14))
        .maybe_price_protection_points(expected_price_protection_points)
        .build();

    let matching_engine = exchange.get_matching_engine(&instrument.id()).unwrap();

    assert_eq!(
        serde_json::to_value(&matching_engine.config).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
}
