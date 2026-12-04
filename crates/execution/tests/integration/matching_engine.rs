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

mod cancellation;
mod expiration;
mod fill_models;
mod order_submission;
mod position_sync;
mod spread;
mod trailing;

use std::{
    cell::RefCell,
    collections::HashSet,
    ops::{Deref, DerefMut},
    rc::Rc,
};

use ahash::AHashSet;
use jiff::{Timestamp, civil::Date, tz::Offset};
use nautilus_common::{
    cache::Cache,
    clock::VirtualClock,
    messages::execution::{
        BatchCancelOrders, CancelAllOrders, CancelOrder, ModifyOrder, SubmitOrder, TradingCommand,
    },
    msgbus::{
        self, MessagingSwitchboard, TypedIntoHandler,
        stubs::{TypedIntoMessageSavingHandler, get_typed_into_message_saving_handler},
    },
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_execution::{
    engine::ExecutionEngine,
    matching_engine::{
        OrderMatchingEngine,
        config::OrderMatchingEngineConfig,
        inflight::InflightOrders,
        orders::{MatchingOrders, OtoCommand},
    },
    models::{
        fee::{CappedOptionFeeModel, FeeModelAny, FixedFeeModel, MakerTakerFeeModel},
        fill::{BestPriceFillModel, DefaultFillModel, FillModel, FillModelAny, FillModelHandle},
    },
};
use nautilus_model::{
    accounts::{CashAccount, MarginAccount},
    data::{
        Bar, BarType, BookOrder, DEPTH10_LEN, IndexPriceUpdate, InstrumentClose, MarkPriceUpdate,
        OptionGreeks, OrderBookDelta, OrderBookDeltas, OrderBookDepth, QuoteTick, TradeTick,
        stubs::OrderBookDeltaTestBuilder,
    },
    enums::{
        AccountType, AggressorSide, AssetClass, BookAction, BookType, ContingencyType,
        InstrumentCloseType, LiquiditySide, MarketStatus, MarketStatusAction, OmsType, OptionKind,
        OrderSide, OrderStatus, OrderType, PositionSide, RecordFlag, SettlementType, TimeInForce,
        TrailingOffsetType, TriggerType,
    },
    events::{
        OrderEmulated, OrderEventAny, OrderEventType, OrderFilled, OrderRejected, OrderReleased,
        account::stubs::margin_account_state,
        order::spec::{OrderEmulatedSpec, OrderFilledSpec, OrderRejectedSpec, OrderReleasedSpec},
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, PositionId, StrategyId,
        Symbol, TradeId, TraderId, VenueOrderId, stubs::account_id,
    },
    instruments::{
        CryptoOption, CryptoPerpetual, Equity, IndexInstrument, Instrument, InstrumentAny,
        OptionContract,
        stubs::{
            binary_option, btcusd_inverse_perp, crypto_perpetual_ethusdt, equity_aapl,
            futures_contract_es, index_instrument_spx,
        },
    },
    orderbook::OrderBook,
    orders::{
        Order, OrderAny, OrderCore, OrderTestBuilder,
        stubs::{TestOrderEventStubs, TestOrderStubs},
    },
    position::Position,
    stubs::TestDefault,
    types::{Currency, Money, Price, Quantity, price::PRICE_UNDEF},
};
use rstest::{fixture, rstest};
use rust_decimal_macros::dec;
use ustr::Ustr;
use uuid::Uuid;

use crate::cache_database::FailNthAddOrderDatabase;

fn utc_timestamp(year: i16, month: i8, day: i8, hour: i8, minute: i8, second: i8) -> Timestamp {
    Offset::UTC
        .to_timestamp(
            Date::new(year, month, day)
                .unwrap()
                .at(hour, minute, second, 0),
        )
        .unwrap()
}

#[fixture]
pub fn test_clock() -> Rc<RefCell<VirtualClock>> {
    Rc::new(RefCell::new(VirtualClock::new()))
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

fn build_order_emulated(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
) -> OrderEmulated {
    OrderEmulatedSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .build()
}

fn build_order_released(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    released_price: Price,
) -> OrderReleased {
    OrderReleasedSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .released_price(released_price)
        .build()
}

#[fixture]
fn order_event_handler() -> TypedIntoMessageSavingHandler<OrderEventAny> {
    let (handler, saving_handler) = get_typed_into_message_saving_handler::<OrderEventAny>(Some(
        Ustr::from("ExecEngine.process"),
    ));
    msgbus::register_order_event_endpoint(MessagingSwitchboard::exec_engine_process(), handler);
    saving_handler
}

#[fixture]
pub fn instrument_eth_usdt(crypto_perpetual_ethusdt: CryptoPerpetual) -> InstrumentAny {
    InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt)
}

// Market buy order with corresponding fill
#[fixture]
pub fn market_order_buy(instrument_eth_usdt: InstrumentAny) -> OrderAny {
    OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build()
}

// Market sell order
#[fixture]
pub fn market_order_sell(instrument_eth_usdt: InstrumentAny) -> OrderAny {
    OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
        .submit(true)
        .build()
}

// For valid ES futures contract currently active
#[fixture]
fn instrument_es() -> InstrumentAny {
    let activation =
        UnixNanos::from(u64::try_from(utc_timestamp(2022, 4, 8, 0, 0, 0).as_nanosecond()).unwrap());
    let expiration =
        UnixNanos::from(u64::try_from(utc_timestamp(2100, 7, 8, 0, 0, 0).as_nanosecond()).unwrap());
    InstrumentAny::FuturesContract(futures_contract_es(Some(activation), Some(expiration)))
}

#[fixture]
fn engine_config() -> OrderMatchingEngineConfig {
    OrderMatchingEngineConfig {
        support_contingent_orders: true,
        use_reduce_only: true,
        ..Default::default()
    }
}

// Caches each submitted order before the engine sees it, as the execution engine does
struct CachingEngine {
    engine: OrderMatchingEngine,
    cache: Rc<RefCell<Cache>>,
}

impl CachingEngine {
    fn process_order(&mut self, order: &mut OrderAny, account_id: AccountId) {
        cache_order(&self.cache, order);
        self.engine.process_order(order, account_id);
    }
}

impl Deref for CachingEngine {
    type Target = OrderMatchingEngine;

    fn deref(&self) -> &Self::Target {
        &self.engine
    }
}

impl DerefMut for CachingEngine {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.engine
    }
}

fn cache_order(cache: &Rc<RefCell<Cache>>, order: &OrderAny) {
    if !cache.borrow().order_exists(&order.client_order_id()) {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }
}

fn get_order_matching_engine(
    instrument: InstrumentAny,
    clock: Option<Rc<RefCell<VirtualClock>>>,
    cache: Option<Rc<RefCell<Cache>>>,
    account_type: Option<AccountType>,
    config: Option<OrderMatchingEngineConfig>,
) -> CachingEngine {
    build_caching_engine(
        instrument,
        BookType::L1_MBP,
        clock,
        cache,
        account_type,
        config,
    )
}

fn get_order_matching_engine_l2(
    instrument: InstrumentAny,
    clock: Option<Rc<RefCell<VirtualClock>>>,
    cache: Option<Rc<RefCell<Cache>>>,
    account_type: Option<AccountType>,
    config: Option<OrderMatchingEngineConfig>,
) -> CachingEngine {
    build_caching_engine(
        instrument,
        BookType::L2_MBP,
        clock,
        cache,
        account_type,
        config,
    )
}

fn build_caching_engine(
    instrument: InstrumentAny,
    book_type: BookType,
    clock: Option<Rc<RefCell<VirtualClock>>>,
    cache: Option<Rc<RefCell<Cache>>>,
    account_type: Option<AccountType>,
    config: Option<OrderMatchingEngineConfig>,
) -> CachingEngine {
    let clock = clock.unwrap_or(Rc::new(RefCell::new(VirtualClock::new())));
    let cache = cache.unwrap_or(Rc::new(RefCell::new(Cache::default())));
    let config = config.unwrap_or_default();

    let engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        book_type,
        OmsType::Netting,
        account_type.unwrap_or(AccountType::Cash),
        clock,
        cache.clone(),
        config,
    );

    CachingEngine { engine, cache }
}

fn crypto_perpetual_with_price_precision(
    instrument: InstrumentAny,
    price_precision: u8,
    price_increment: &str,
) -> InstrumentAny {
    match instrument {
        InstrumentAny::CryptoPerpetual(mut crypto_perp) => {
            crypto_perp.price_precision = price_precision;
            crypto_perp.price_increment = Price::from(price_increment);
            InstrumentAny::CryptoPerpetual(crypto_perp)
        }
        _ => panic!("Test fixture expected CryptoPerpetual instrument"),
    }
}

fn crypto_perpetual_with_size_precision(
    instrument: InstrumentAny,
    size_precision: u8,
    size_increment: &str,
) -> InstrumentAny {
    match instrument {
        InstrumentAny::CryptoPerpetual(mut crypto_perp) => {
            crypto_perp.size_precision = size_precision;
            crypto_perp.size_increment = Quantity::from(size_increment);
            InstrumentAny::CryptoPerpetual(crypto_perp)
        }
        _ => panic!("Test fixture expected CryptoPerpetual instrument"),
    }
}

fn order_event_handler_with_cache(
    cache: Rc<RefCell<Cache>>,
) -> TypedIntoMessageSavingHandler<OrderEventAny> {
    use nautilus_common::msgbus::typed_handler::TypedIntoHandler;

    let messages: Rc<RefCell<Vec<OrderEventAny>>> = Rc::new(RefCell::new(Vec::new()));
    let messages_for_handler = messages.clone();

    msgbus::register_order_event_endpoint(
        MessagingSwitchboard::exec_engine_process(),
        TypedIntoHandler::from(move |event: OrderEventAny| {
            if let Ok(mut cache_ref) = cache.try_borrow_mut() {
                let _ = cache_ref.update_order(&event);
            }

            // Save the event for test assertions
            messages_for_handler.borrow_mut().push(event);
        }),
    );

    TypedIntoMessageSavingHandler::new_with_messages(
        Some(Ustr::from("ExecEngine.process")),
        messages,
    )
}

fn get_order_event_handler_messages(
    event_handler: &TypedIntoMessageSavingHandler<OrderEventAny>,
) -> Vec<OrderEventAny> {
    event_handler.get_messages()
}

fn clear_order_event_handler_messages(
    event_handler: &TypedIntoMessageSavingHandler<OrderEventAny>,
) {
    event_handler.clear();
}

#[rstest]
fn test_process_order_when_instrument_already_expired(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    mut market_order_buy: OrderAny,
    test_clock: Rc<RefCell<VirtualClock>>,
) {
    let instrument = InstrumentAny::FuturesContract(futures_contract_es(None, None));

    // Set current timestamp ns to be higher than es instrument activation (1.1.2024)
    test_clock
        .borrow_mut()
        .set_time(UnixNanos::from(1_704_067_200_000_000_000));

    let mut engine = get_order_matching_engine(instrument, Some(test_clock), None, None, None);

    engine.process_order(&mut market_order_buy, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let first_message = saved_messages.first().unwrap();
    assert_eq!(first_message.event_type(), OrderEventType::Rejected);
    assert_eq!(
        first_message.message().unwrap(),
        Ustr::from("Contract ESZ21.GLBX has expired, expiration 1639699200000000000")
    );
}

#[rstest]
fn test_process_order_when_instrument_not_active(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    mut market_order_buy: OrderAny,
) {
    let activation =
        UnixNanos::from(u64::try_from(utc_timestamp(2222, 4, 8, 0, 0, 0).as_nanosecond()).unwrap());
    let expiration =
        UnixNanos::from(u64::try_from(utc_timestamp(2223, 7, 8, 0, 0, 0).as_nanosecond()).unwrap());
    let instrument =
        InstrumentAny::FuturesContract(futures_contract_es(Some(activation), Some(expiration)));

    // Create engine and process order
    let mut engine = get_order_matching_engine(instrument, None, None, None, None);

    engine.process_order(&mut market_order_buy, account_id);

    // Get messages and test
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let first_message = saved_messages.first().unwrap();
    assert_eq!(first_message.event_type(), OrderEventType::Rejected);
    assert_eq!(
        first_message.message().unwrap(),
        Ustr::from("Contract ESZ21.GLBX is not yet active, activation 7960723200000000000")
    );
}

#[rstest]
#[case::market_lower(OrderType::Market, "1", "1500", "1500", None)]
#[case::market_equal(OrderType::Market, "1.000", "1500.00", "1500.00", None)]
#[case::limit_lower(OrderType::Limit, "1", "1500", "1500", None)]
#[case::limit_equal(OrderType::Limit, "1.000", "1500.00", "1500.00", None)]
#[case::limit_price_lower(OrderType::Limit, "1.000", "1500", "1500.00", None)]
#[case::stop_lower(OrderType::StopMarket, "1", "1500", "1500", None)]
#[case::stop_equal(OrderType::StopMarket, "1.000", "1500.00", "1500.00", None)]
#[case::stop_trigger_lower(OrderType::StopMarket, "1.000", "1500.00", "1500", None)]
#[case::display_lower(OrderType::Limit, "1.000", "1500.00", "1500.00", Some("1"))]
#[case::display_equal(OrderType::Limit, "1.000", "1500.00", "1500.00", Some("1.000"))]
fn test_process_order_representable_precision(
    #[case] order_type: OrderType,
    #[case] quantity: &str,
    #[case] price: &str,
    #[case] trigger_price: &str,
    #[case] display_qty: Option<&str>,
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        Some(OrderMatchingEngineConfig {
            reject_stop_orders: false,
            ..Default::default()
        }),
    );
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(quantity))
        .submit(true);

    if order_type == OrderType::Limit {
        builder.price(Price::from(price));
    }

    if let Some(display_qty) = display_qty {
        builder.display_qty(Quantity::from(display_qty));
    }

    if order_type == OrderType::StopMarket {
        builder.trigger_price(Price::from(trigger_price));
    }
    let mut order = builder.build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    engine
        .process_order_book_delta(
            &OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
                .book_action(BookAction::Add)
                .book_order(BookOrder::new(
                    OrderSide::Sell,
                    Price::from("1500.00"),
                    Quantity::from("0.500"),
                    1,
                ))
                .build(),
        )
        .unwrap();

    engine.process_order(&mut order, account_id);

    let messages = handler.get_messages();
    assert!(
        !messages
            .iter()
            .any(|event| event.event_type() == OrderEventType::Rejected)
    );
    let cache = cache.borrow();
    let cached = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(cached.status(), OrderStatus::PartiallyFilled);
    assert_eq!(cached.filled_qty().as_decimal(), dec!(0.500));
    assert_eq!(cached.leaves_qty().as_decimal(), dec!(0.500));
    let fill = messages
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .unwrap();
    assert_eq!(fill.last_qty.as_decimal(), dec!(0.500));
    assert_eq!(fill.last_px.as_decimal(), dec!(1500.00));
}

#[rstest]
fn test_process_order_when_invalid_quantity_precision(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // Create market order with invalid quantity precision 4 for eth/usdt precision of 3
    let mut market_order_invalid_precision = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0000"))
        .submit(true)
        .build();

    // Create engine and process order
    let mut engine = get_order_matching_engine(instrument_eth_usdt, None, None, None, None);

    engine.process_order(&mut market_order_invalid_precision, account_id);

    // Get messages and test
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let first_message = saved_messages.first().unwrap();
    assert_eq!(first_message.event_type(), OrderEventType::Rejected);
    assert_eq!(
        first_message.message().unwrap(),
        Ustr::from(
            "Invalid order quantity precision for order O-19700101-000000-001-001-1, was 4 when ETHUSDT-PERP.BINANCE size precision is 3"
        )
    );
}

#[rstest]
fn test_process_order_when_invalid_display_qty_precision(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1490.00"))
        .quantity(Quantity::from("1.000"))
        .display_qty(Quantity::from("0.0001"))
        .submit(true)
        .build();
    let mut engine = get_order_matching_engine(instrument_eth_usdt, None, None, None, None);

    engine.process_order(&mut limit_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let first_message = saved_messages.first().unwrap();
    assert_eq!(first_message.event_type(), OrderEventType::Rejected);
    assert_eq!(
        first_message.message().unwrap(),
        Ustr::from(
            "Invalid order display quantity precision for order O-19700101-000000-001-001-1, was 4 when ETHUSDT-PERP.BINANCE size precision is 3"
        )
    );
}

#[rstest]
fn test_process_order_when_invalid_price_precision(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_es: InstrumentAny,
    test_clock: Rc<RefCell<VirtualClock>>,
) {
    // Create engine and process order
    // Set current timestamp ns to be higher than es instrument activation (1.1.2024)
    test_clock
        .borrow_mut()
        .set_time(UnixNanos::from(1_704_067_200_000_000_000));
    let mut engine =
        get_order_matching_engine(instrument_es.clone(), Some(test_clock), None, None, None);

    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_es.id())
        .side(OrderSide::Sell)
        .price(Price::from("100.12333")) // <-- Wrong price precision for es futures contract (which is 2)
        .quantity(Quantity::from("1"))
        .submit(true)
        .build();

    engine.process_order(&mut limit_order, account_id);

    // Get messages and test
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let first_message = saved_messages.first().unwrap();
    assert_eq!(first_message.event_type(), OrderEventType::Rejected);
    assert_eq!(
        first_message.message().unwrap(),
        Ustr::from(
            "Invalid order price precision for order O-19700101-000000-001-001-1, was 5 when ESZ21.GLBX price precision is 2"
        )
    );
}

#[rstest]
fn test_process_order_when_invalid_trigger_price_precision(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_es: InstrumentAny,
    test_clock: Rc<RefCell<VirtualClock>>,
) {
    // Create engine and process order
    // Set current timestamp ns to be higher than es instrument activation (1.1.2024)
    test_clock
        .borrow_mut()
        .set_time(UnixNanos::from(1_704_067_200_000_000_000));
    let mut engine =
        get_order_matching_engine(instrument_es.clone(), Some(test_clock), None, None, None);
    let mut stop_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_es.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::from("100.12333")) // <-- Wrong trigger price precision for es futures contract (which is 2)
        .quantity(Quantity::from("1"))
        .submit(true)
        .build();

    engine.process_order(&mut stop_order, account_id);

    // Get messages and test
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let first_message = saved_messages.first().unwrap();
    assert_eq!(first_message.event_type(), OrderEventType::Rejected);
    assert_eq!(
        first_message.message().unwrap(),
        Ustr::from(
            "Invalid order trigger price precision for order O-19700101-000000-001-001-1, was 5 when ESZ21.GLBX price precision is 2"
        )
    );
}

#[rstest]
#[case::price(
    OrderType::Limit,
    "Invalid order price 1500.10 for order O-19700101-000000-001-001-1, not a multiple of ETHUSDT-PERP.BINANCE price increment 0.25"
)]
#[case::trigger_price(
    OrderType::StopMarket,
    "Invalid order trigger price 1500.10 for order O-19700101-000000-001-001-1, not a multiple of ETHUSDT-PERP.BINANCE price increment 0.25"
)]
fn test_process_order_rejects_price_off_price_increment(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] order_type: OrderType,
    #[case] expected_reason: &str,
) {
    let instrument = crypto_perpetual_with_price_precision(instrument_eth_usdt, 2, "0.25");
    let mut engine = get_order_matching_engine(instrument.clone(), None, None, None, None);
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .submit(true);

    if order_type == OrderType::Limit {
        builder.price(Price::from("1500.10"));
    } else {
        builder.trigger_price(Price::from("1500.10"));
    }

    let mut order = builder.build();

    engine.process_order(&mut order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);

    let rejected = match saved_messages.first().unwrap() {
        OrderEventAny::Rejected(rejected) => rejected,
        other => panic!("Expected OrderRejected, was {other:?}"),
    };

    assert_eq!(rejected.client_order_id, order.client_order_id());
    assert_eq!(rejected.reason, Ustr::from(expected_reason));
    assert!(!engine.order_exists(order.client_order_id()));
}

#[rstest]
#[case::price_precision(
    OrderType::Limit,
    Some("1500.125"),
    None,
    "Invalid update price precision 3, expected 2 for ETHUSDT-PERP.BINANCE"
)]
#[case::price_increment(
    OrderType::Limit,
    Some("1500.10"),
    None,
    "Invalid update price 1500.10, not a multiple of ETHUSDT-PERP.BINANCE price increment 0.25"
)]
#[case::trigger_price_precision(
    OrderType::StopMarket,
    None,
    Some("1600.125"),
    "Invalid update trigger_price precision 3, expected 2 for ETHUSDT-PERP.BINANCE"
)]
#[case::trigger_price_increment(
    OrderType::StopMarket,
    None,
    Some("1600.10"),
    "Invalid update trigger_price 1600.10, not a multiple of ETHUSDT-PERP.BINANCE price increment 0.25"
)]
fn test_process_modify_rejects_invalid_price(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] order_type: OrderType,
    #[case] new_price: Option<&str>,
    #[case] new_trigger_price: Option<&str>,
    #[case] expected_reason: &str,
) {
    let instrument = crypto_perpetual_with_price_precision(instrument_eth_usdt, 2, "0.25");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine =
        get_order_matching_engine_l2(instrument.clone(), None, Some(cache), None, None);
    engine
        .process_order_book_delta(
            &OrderBookDeltaTestBuilder::new(instrument.id())
                .book_action(BookAction::Add)
                .book_order(BookOrder::new(
                    OrderSide::Sell,
                    Price::from("1550.00"),
                    Quantity::from("1.000"),
                    1,
                ))
                .build(),
        )
        .unwrap();

    // A resting BUY limit below the ask, or a BUY stop above it
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .submit(true);

    if order_type == OrderType::Limit {
        builder.price(Price::from("1500.00"));
    } else {
        builder.trigger_price(Price::from("1600.00"));
    }

    let mut order = builder.build();
    engine.process_order(&mut order, account_id);
    let resting_before = *engine
        .get_core()
        .get_order(order.client_order_id())
        .unwrap();
    clear_order_event_handler_messages(&order_event_handler);

    let modify = ModifyOrder::new(
        order.trader_id(),
        None,
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        None,
        None,
        new_price.map(Price::from),
        new_trigger_price.map(Price::from),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine.process_modify(&modify, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);

    let rejected = match saved_messages.first().unwrap() {
        OrderEventAny::ModifyRejected(rejected) => rejected,
        other => panic!("Expected OrderModifyRejected, was {other:?}"),
    };

    assert_eq!(rejected.causation_id, Some(modify.command_id));
    assert_eq!(rejected.client_order_id, order.client_order_id());
    assert_eq!(rejected.reason, Ustr::from(expected_reason));
    assert_eq!(
        *engine
            .get_core()
            .get_order(order.client_order_id())
            .unwrap(),
        resting_before
    );
}

#[rstest]
fn test_process_order_when_shorting_equity_without_margin_account(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    equity_aapl: Equity,
) {
    let instrument = InstrumentAny::Equity(equity_aapl);

    let mut market_order_sell = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1"))
        .submit(true)
        .build();

    // Create engine and process order
    let mut engine = get_order_matching_engine(instrument, None, None, None, None);

    engine.process_order(&mut market_order_sell, account_id);

    // Get messages and test
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let first_message = saved_messages.first().unwrap();
    assert_eq!(first_message.event_type(), OrderEventType::Rejected);
    assert_eq!(
        first_message.message().unwrap(),
        Ustr::from(
            "Short selling not permitted on a CASH account with position None and \
            order MarketOrder(SELL 1 AAPL.XNAS @ MARKET GTC, status=SUBMITTED, \
            client_order_id=O-19700101-000000-001-001-1, venue_order_id=None, position_id=None, \
            exec_algorithm_id=None, exec_spawn_id=None, tags=None)"
        )
    );
}

#[rstest]
fn test_process_order_when_invalid_reduce_only(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    engine_config: OrderMatchingEngineConfig,
) {
    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        None,
        None,
        Some(engine_config),
    );
    let mut market_order_reduce = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .reduce_only(true)
        .submit(true)
        .build();

    engine.process_order(&mut market_order_reduce, account_id);

    // Get messages and test
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let first_message = saved_messages.first().unwrap();
    assert_eq!(first_message.event_type(), OrderEventType::Rejected);
    assert_eq!(
        first_message.message().unwrap(),
        Ustr::from(
            "Reduce-only order O-19700101-000000-001-001-1 (MARKET-BUY) would have increased position"
        )
    );
}

#[rstest]
#[case::paused(MarketStatusAction::Pause, MarketStatus::Paused)]
#[case::suspended(MarketStatusAction::Suspend, MarketStatus::Suspended)]
#[case::closed(MarketStatusAction::Close, MarketStatus::Closed)]
fn test_process_order_rejects_when_market_not_open_and_accepts_after_reopen(
    #[case] close_action: MarketStatusAction,
    #[case] expected_status: MarketStatus,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    let mut engine =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);
    engine.process_status(close_action);
    assert_eq!(engine.market_status, expected_status);

    let rejected_client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut rejected_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(rejected_client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut rejected_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let rejected = match saved_messages.first().unwrap() {
        OrderEventAny::Rejected(rejected) => rejected,
        event => panic!("Expected OrderRejected event, was {event:?}"),
    };
    assert_eq!(rejected.client_order_id, rejected_client_order_id);
    assert!(rejected.reason.contains(expected_status.as_ref()));
    assert!(!engine.order_exists(rejected_client_order_id));

    clear_order_event_handler_messages(&order_event_handler);
    engine.process_status(MarketStatusAction::Trading);
    assert_eq!(engine.market_status, MarketStatus::Open);

    let accepted_client_order_id = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut accepted_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(accepted_client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut accepted_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let accepted = match saved_messages.first().unwrap() {
        OrderEventAny::Accepted(accepted) => accepted,
        event => panic!("Expected OrderAccepted event, was {event:?}"),
    };
    assert_eq!(accepted.client_order_id, accepted_client_order_id);
    assert!(engine.order_exists(accepted_client_order_id));
}

// A modify while the market is not open must not fill against the book the market left
#[rstest]
#[case::halted(MarketStatusAction::Halt, MarketStatus::Closed)]
#[case::paused(MarketStatusAction::Pause, MarketStatus::Paused)]
#[case::suspended(MarketStatusAction::Suspend, MarketStatus::Suspended)]
#[case::closed(MarketStatusAction::Close, MarketStatus::Closed)]
fn test_process_modify_rejects_when_market_not_open_and_applies_after_reopen(
    #[case] close_action: MarketStatusAction,
    #[case] expected_status: MarketStatus,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    for (side, price, order_id) in [
        (OrderSide::Buy, "1500.00", 1),
        (OrderSide::Sell, "1501.00", 2),
    ] {
        let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                side,
                Price::from(price),
                Quantity::from("1.000"),
                order_id,
            ))
            .build();
        engine.process_order_book_delta(&delta).unwrap();
    }

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .price(Price::from("1510.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    let modify = |price: &str| {
        ModifyOrder::new(
            TraderId::test_default(),
            Some(ClientId::from("CLIENT-001")),
            StrategyId::test_default(),
            instrument_eth_usdt.id(),
            client_order_id,
            None,
            None,
            Some(Price::from(price)),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None, // correlation_id
        )
    };

    engine.process_status(close_action);
    assert_eq!(engine.market_status, expected_status);

    // Crossing the bid the market left (1500.00), then not crossing it
    for price in ["1499.00", "1505.00"] {
        let command = modify(price);
        engine.process_modify(&command, account_id);

        let saved_messages = get_order_event_handler_messages(&order_event_handler);
        assert_eq!(saved_messages.len(), 1, "{saved_messages:?}");
        let rejected = match saved_messages.first().unwrap() {
            OrderEventAny::ModifyRejected(rejected) => rejected,
            event => panic!("Expected OrderModifyRejected event, was {event:?}"),
        };
        assert_eq!(rejected.causation_id, Some(command.command_id));
        assert_eq!(
            rejected.reason.as_str(),
            format!(
                "Market {} is {expected_status}, cannot modify order {client_order_id}",
                instrument_eth_usdt.id()
            )
        );
        assert_eq!(
            cache.borrow().order(&client_order_id).unwrap().price(),
            Some(Price::from("1510.00"))
        );
        assert!(engine.order_exists(client_order_id));
        clear_order_event_handler_messages(&order_event_handler);
    }

    engine.process_status(MarketStatusAction::Trading);
    assert_eq!(engine.market_status, MarketStatus::Open);
    engine.process_modify(&modify("1499.00"), account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let filled = saved_messages
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(filled) => Some(filled),
            _ => None,
        })
        .unwrap_or_else(|| panic!("Expected OrderFilled event, was {saved_messages:?}"));
    assert_eq!(filled.last_px, Price::from("1500.00"));
}

#[rstest]
#[case::halted(MarketStatusAction::Halt, MarketStatus::Closed)]
#[case::paused(MarketStatusAction::Pause, MarketStatus::Paused)]
#[case::suspended(MarketStatusAction::Suspend, MarketStatus::Suspended)]
#[case::closed(MarketStatusAction::Close, MarketStatus::Closed)]
fn test_reset_restores_market_status_after_venue_status(
    #[case] close_action: MarketStatusAction,
    #[case] expected_status: MarketStatus,
    instrument_eth_usdt: InstrumentAny,
) {
    let mut engine = get_order_matching_engine_l2(instrument_eth_usdt, None, None, None, None);
    engine.process_status(close_action);
    assert_eq!(engine.market_status, expected_status);

    engine.reset();

    assert_eq!(engine.market_status, MarketStatus::Open);
}

#[rstest]
fn test_market_status_pause_blocks_matching_until_trading_resumes(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let resting_bid_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut resting_bid = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1499.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(resting_bid_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut resting_bid, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    engine_l2.process_status(MarketStatusAction::Pause);
    assert_eq!(engine_l2.market_status, MarketStatus::Paused);

    let matching_ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1498.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&matching_ask).unwrap();

    let paused_messages = get_order_event_handler_messages(&order_event_handler);
    assert!(
        paused_messages
            .iter()
            .all(|event| !matches!(event, OrderEventAny::Filled(_))),
        "paused market must not fill resting orders, was {paused_messages:?}",
    );
    assert!(engine_l2.order_exists(resting_bid_id));

    engine_l2.process_status(MarketStatusAction::Trading);
    engine_l2.iterate(UnixNanos::from(2_u64), AggressorSide::NoAggressor);

    let resumed_messages = get_order_event_handler_messages(&order_event_handler);
    let fill = resumed_messages
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .expect("resting order should fill after market reopens");
    assert_eq!(fill.client_order_id, resting_bid_id);
}

#[rstest]
fn test_process_order_when_invalid_contingent_orders(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_es: InstrumentAny,
    engine_config: OrderMatchingEngineConfig,
    test_clock: Rc<RefCell<VirtualClock>>,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    // Set current timestamp ns to be higher than es instrument activation (1.1.2024)
    test_clock
        .borrow_mut()
        .set_time(UnixNanos::from(1_704_067_200_000_000_000));
    let mut engine = get_order_matching_engine(
        instrument_es.clone(),
        Some(test_clock),
        Some(cache.clone()),
        None,
        Some(engine_config),
    );

    let entry_client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let stop_loss_client_order_id = ClientOrderId::from("O-19700101-000000-001-001-2");

    // Create entry market order
    let mut entry_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_es.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![stop_loss_client_order_id])
        .client_order_id(entry_client_order_id)
        .submit(true)
        .build();
    // Set entry order status to Rejected with proper event
    let rejected_event = OrderRejected::default();
    entry_order
        .apply(OrderEventAny::Rejected(rejected_event))
        .unwrap();

    // Create stop loss order
    let stop_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_es.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::from("0.95"))
        .quantity(Quantity::from(1))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![entry_client_order_id])
        .client_order_id(stop_loss_client_order_id)
        .parent_order_id(entry_client_order_id)
        .submit(true)
        .build();
    // Make it Accepted
    let mut accepted_stop_order = TestOrderStubs::make_accepted_order(&stop_order);

    // 1. Save entry order in the cache as it will be loaded by the matching engine
    // 2. Send the stop loss order which has parent of entry order
    cache
        .as_ref()
        .borrow_mut()
        .add_order(entry_order.clone(), None, None, false)
        .unwrap();
    engine.process_order(&mut accepted_stop_order, account_id);

    // Get messages and test
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let first_message = saved_messages.first().unwrap();
    assert_eq!(first_message.event_type(), OrderEventType::Rejected);
    assert_eq!(
        first_message.message().unwrap(),
        Ustr::from(format!("Rejected OTO order from {entry_client_order_id}").as_str())
    );
}

#[rstest]
fn test_process_order_when_closed_linked_order(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_es: InstrumentAny,
    engine_config: OrderMatchingEngineConfig,
    test_clock: Rc<RefCell<VirtualClock>>,
) {
    // Set current timestamp ns to be higher than es instrument activation (1.1.2024)
    test_clock
        .borrow_mut()
        .set_time(UnixNanos::from(1_704_067_200_000_000_000));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut engine = get_order_matching_engine(
        instrument_es.clone(),
        Some(test_clock),
        Some(cache.clone()),
        None,
        Some(engine_config),
    );

    // Set current timestamp ns to be higher than es instrument activation
    let stop_loss_client_order_id = ClientOrderId::from("O-19700101-000000-001-001-2");
    let take_profit_client_order_id = ClientOrderId::from("O-19700101-000000-001-001-3");

    // Create two linked orders: stop loss and take profit
    let mut stop_loss_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_es.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::from("0.95"))
        .quantity(Quantity::from(1))
        .contingency_type(ContingencyType::Oco)
        .client_order_id(stop_loss_client_order_id)
        .linked_order_ids(vec![take_profit_client_order_id])
        .submit(true)
        .build();
    let take_profit_order = OrderTestBuilder::new(OrderType::MarketIfTouched)
        .instrument_id(instrument_es.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::from("1.1"))
        .quantity(Quantity::from(1))
        .contingency_type(ContingencyType::Oco)
        .client_order_id(take_profit_client_order_id)
        .linked_order_ids(vec![stop_loss_client_order_id])
        .submit(true)
        .build();
    // Set stop loss order status to Rejected with proper event
    let rejected_event: OrderRejected = OrderRejectedSpec::builder()
        .client_order_id(stop_loss_client_order_id)
        .reason(Ustr::from("Rejected"))
        .build();
    stop_loss_order
        .apply(OrderEventAny::Rejected(rejected_event))
        .unwrap();

    // Make take profit order Accepted
    let mut accepted_take_profit = TestOrderStubs::make_accepted_order(&take_profit_order);

    // 1. Save stop loss order in cache which is rejected and closed is set to true
    // 2. Send the take profit order which has linked the stop loss order
    cache
        .as_ref()
        .borrow_mut()
        .add_order(stop_loss_order.clone(), None, None, false)
        .unwrap();
    let _stop_loss_closed_after = stop_loss_order.is_closed();
    engine.process_order(&mut accepted_take_profit, account_id);

    // Get messages and test
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let first_message = saved_messages.first().unwrap();
    assert_eq!(first_message.event_type(), OrderEventType::Rejected);
    assert_eq!(
        first_message.message().unwrap(),
        Ustr::from(format!("Contingent order {stop_loss_client_order_id} already closed").as_str())
    );
}

#[rstest]
fn test_process_bracket_order_list_does_not_double_submit_children(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    engine_config: OrderMatchingEngineConfig,
) {
    // Regression for discussion #4040: duplicate process_order on OTO children
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        Some(engine_config),
    );

    // Ask side only: market BUY fills, SELL SL/TP have no bid to match
    let ask = BookOrder::new(
        OrderSide::Sell,
        Price::from("1500.00"),
        Quantity::from("10.000"),
        1,
    );
    engine
        .process_order_book_delta(
            &OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
                .book_action(BookAction::Add)
                .book_order(ask)
                .build(),
        )
        .unwrap();

    let entry_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let sl_id = ClientOrderId::from("O-19700101-000000-001-001-2");
    let tp_id = ClientOrderId::from("O-19700101-000000-001-001-3");

    let mut entry = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(entry_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![sl_id, tp_id])
        .submit(true)
        .build();
    let mut sl = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::from("100.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(sl_id)
        .parent_order_id(entry_id)
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![tp_id])
        .submit(true)
        .build();
    let mut tp = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .price(Price::from("3000.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(tp_id)
        .parent_order_id(entry_id)
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![sl_id])
        .submit(true)
        .build();

    {
        let mut cache_mut = cache.borrow_mut();
        cache_mut
            .add_order(entry.clone(), None, None, false)
            .unwrap();
        cache_mut.add_order(sl.clone(), None, None, false).unwrap();
        cache_mut.add_order(tp.clone(), None, None, false).unwrap();
    }

    // Mirror `SimulatedExchange::process_trading_command` for SubmitOrderList
    engine.process_order(&mut entry, account_id);
    engine.process_order(&mut sl, account_id);
    engine.process_order(&mut tp, account_id);

    let events = get_order_event_handler_messages(&order_event_handler);
    let already_exists = events
        .iter()
        .filter(|e| {
            e.event_type() == OrderEventType::Rejected
                && e.message().is_some_and(|m| m.contains("already exists"))
        })
        .count();
    assert_eq!(
        already_exists, 0,
        "No bracket child should be rejected with 'Order already exists'; events: {events:?}",
    );

    let filled = events
        .iter()
        .filter(|e| e.event_type() == OrderEventType::Filled)
        .count();
    let accepted = events
        .iter()
        .filter(|e| e.event_type() == OrderEventType::Accepted)
        .count();
    assert_eq!(filled, 1, "entry should fill exactly once");
    assert_eq!(
        accepted, 2,
        "SL and TP should each be accepted exactly once"
    );
}

#[rstest]
fn test_process_order_rejects_oto_child_of_rejected_parent(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    engine_config: OrderMatchingEngineConfig,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        Some(engine_config),
    );
    engine
        .process_order_book_delta(
            &OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
                .book_action(BookAction::Add)
                .book_order(BookOrder::new(
                    OrderSide::Sell,
                    Price::from("1500.00"),
                    Quantity::from("10.000"),
                    1,
                ))
                .build(),
        )
        .unwrap();
    let parent_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let child_id = ClientOrderId::from("O-19700101-000000-001-001-2");

    // Post-only entry at the ask would take liquidity, so the venue rejects it
    let mut parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .post_only(true)
        .client_order_id(parent_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let mut child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .price(Price::from("1600.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(child_id)
        .parent_order_id(parent_id)
        .submit(true)
        .build();

    cache_order(&cache, &child);
    engine.process_order(&mut parent, account_id);
    engine.process_order(&mut child, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);

    let parent_rejected = match saved_messages.first().unwrap() {
        OrderEventAny::Rejected(rejected) => rejected,
        other => panic!("Expected OrderRejected, was {other:?}"),
    };

    assert_eq!(parent_rejected.client_order_id, parent_id);

    let child_rejected = match saved_messages.get(1).unwrap() {
        OrderEventAny::Rejected(rejected) => rejected,
        other => panic!("Expected OrderRejected, was {other:?}"),
    };

    assert_eq!(child_rejected.client_order_id, child_id);
    assert_eq!(
        child_rejected.reason,
        Ustr::from(format!("Rejected OTO order from {parent_id}").as_str())
    );
    assert_eq!(
        cache.borrow().order(&child_id).unwrap().status(),
        OrderStatus::Rejected
    );
}

#[rstest]
fn test_process_market_order_no_market_rejected(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    mut market_order_buy: OrderAny,
    mut market_order_sell: OrderAny,
) {
    // Create engine and process order
    let mut engine = get_order_matching_engine(instrument_eth_usdt, None, None, None, None);

    engine.process_order(&mut market_order_buy, account_id);
    engine.process_order(&mut market_order_sell, account_id);

    // Get messages and test
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);
    let first = saved_messages.first().unwrap();
    let second = saved_messages.get(1).unwrap();
    assert_eq!(first.event_type(), OrderEventType::Rejected);
    assert_eq!(second.event_type(), OrderEventType::Rejected);
    assert_eq!(
        first.message().unwrap(),
        Ustr::from("No market for ETHUSDT-PERP.BINANCE")
    );
    assert_eq!(
        second.message().unwrap(),
        Ustr::from("No market for ETHUSDT-PERP.BINANCE")
    );
}

#[rstest]
#[case::at_the_open(TimeInForce::AtTheOpen, "AT_THE_OPEN")]
#[case::at_the_close(TimeInForce::AtTheClose, "AT_THE_CLOSE")]
fn test_process_market_order_at_the_open_or_close_rejected(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] time_in_force: TimeInForce,
    #[case] tif_str: &str,
) {
    let mut engine = get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, None);

    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .time_in_force(time_in_force)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();

    engine.process_order(&mut market_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let first = saved_messages.first().unwrap();
    assert_eq!(first.event_type(), OrderEventType::Rejected);
    assert_eq!(
        first.message().unwrap(),
        Ustr::from(format!("time in force {tif_str} is not currently supported").as_str())
    );
}

#[rstest]
#[case::at_the_open(TimeInForce::AtTheOpen, "AT_THE_OPEN")]
#[case::at_the_close(TimeInForce::AtTheClose, "AT_THE_CLOSE")]
fn test_process_limit_order_at_the_open_or_close_rejected(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] time_in_force: TimeInForce,
    #[case] tif_str: &str,
) {
    let mut engine = get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, None);

    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .time_in_force(time_in_force)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();

    engine.process_order(&mut limit_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let first = saved_messages.first().unwrap();
    assert_eq!(first.event_type(), OrderEventType::Rejected);
    assert_eq!(
        first.message().unwrap(),
        Ustr::from(format!("time in force {tif_str} is not currently supported").as_str())
    );
}

#[rstest]
fn test_bid_ask_initialized(instrument_es: InstrumentAny) {
    let mut engine_l2 = get_order_matching_engine_l2(instrument_es.clone(), None, None, None, None);
    // Create bid and ask orderbook delta and check if
    // bid and ask are initialized in order matching core
    let book_order_buy = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.00"),
        Quantity::from("1"),
        0,
    );
    let book_order_sell = BookOrder::new(
        OrderSide::Sell,
        Price::from("101.00"),
        Quantity::from("1"),
        0,
    );
    let orderbook_delta_buy = OrderBookDeltaTestBuilder::new(instrument_es.id())
        .book_action(BookAction::Add)
        .book_order(book_order_buy)
        .build();
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_es.id())
        .book_action(BookAction::Add)
        .book_order(book_order_sell)
        .build();

    engine_l2
        .process_order_book_delta(&orderbook_delta_buy)
        .unwrap();
    assert_eq!(engine_l2.get_core().bid, Some(Price::from("100.00")));
    assert_eq!(engine_l2.get_core().ask, None);

    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();
    assert_eq!(engine_l2.get_core().bid, Some(Price::from("100.00")));
    assert_eq!(engine_l2.get_core().ask, Some(Price::from("101.00")));
}

#[rstest]
#[case::initialized(OrderStatus::Initialized)]
#[case::released(OrderStatus::Released)]
#[case::submitted(OrderStatus::Submitted)]
fn test_not_enough_quantity_filled_fok_order(
    #[case] initial_status: OrderStatus,
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();

    let mut builder = OrderTestBuilder::new(OrderType::Market);
    builder
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .time_in_force(TimeInForce::Fok);

    if initial_status == OrderStatus::Submitted {
        builder.submit(true);
    }
    let mut market_order = builder.build();
    if initial_status == OrderStatus::Released {
        apply_released_status(&mut market_order, Price::from("1500.00"));
    }
    assert_eq!(market_order.status(), initial_status);

    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();
    engine_l2.process_order(&mut market_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let first_message = saved_messages.first().unwrap();
    assert_eq!(first_message.event_type(), OrderEventType::Canceled);
    let canceled = match first_message {
        OrderEventAny::Canceled(canceled) => canceled,
        _ => panic!("Expected OrderCanceled event in first message"),
    };
    assert_eq!(canceled.client_order_id, market_order.client_order_id());
}

#[rstest]
fn test_valid_market_buy(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    // Create 2 orderbook deltas and appropriate market order
    let book_order_1 = BookOrder::new(
        OrderSide::Sell,
        Price::from("1500.00"),
        Quantity::from("1.000"),
        1,
    );
    let book_order_2 = BookOrder::new(
        OrderSide::Sell,
        Price::from("1510.00"),
        Quantity::from("1.000"),
        1,
    );
    let orderbook_delta_sell_1 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(book_order_1)
        .build();
    let orderbook_delta_sell_2 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(book_order_2)
        .build();

    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();

    // Process orderbook deltas to add liquidity then process market order
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell_1)
        .unwrap();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell_2)
        .unwrap();
    engine_l2.process_order(&mut market_order, account_id);

    // We need to test that two Order filled events were generated where with correct prices and quantities
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);
    let event1 = saved_messages.first().unwrap();
    let fill1 = match event1 {
        OrderEventAny::Filled(fill) => fill,
        _ => panic!("Expected OrderFilled event in first message"),
    };
    let event2 = saved_messages.get(1).unwrap();
    let fill2 = match event2 {
        OrderEventAny::Filled(fill) => fill,
        _ => panic!("Expected OrderFilled event in second message"),
    };
    // Check correct prices and quantities
    assert_eq!(fill1.last_px, Price::from("1500.00"));
    assert_eq!(fill1.last_qty, Quantity::from("1.000"));
    assert_eq!(fill2.last_px, Price::from("1510.00"));
    assert_eq!(fill2.last_qty, Quantity::from("1.000"));
}

#[rstest]
fn test_market_fill_caps_pending_cached_quantity_before_commission(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));

    let engine_l2 = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::new(dec!(0.0002), dec!(0.0004))).into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Cash,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let mut engine_l2 = CachingEngine {
        engine: engine_l2,
        cache,
    };

    let ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.500"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&ask).unwrap();

    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-CAP"))
        .submit(true)
        .build();

    engine_l2.process_order(&mut market_order, account_id);
    engine_l2.fill_market_order(market_order.client_order_id());

    let fills: Vec<OrderFilled> = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 2);
    assert_eq!(fills[0].last_qty, Quantity::from("1.500"));
    assert_eq!(fills[1].last_qty, Quantity::from("0.500"));

    let commission = fills[1].commission.expect("expected commission");
    let expected_commission =
        fills[1].last_qty.as_decimal() * fills[1].last_px.as_decimal() * dec!(0.0004);
    assert_eq!(commission.currency, instrument_eth_usdt.quote_currency());
    assert_eq!(commission.as_decimal(), expected_commission);
}

#[rstest]
fn test_market_order_with_acks_generates_accepted_then_filled(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        use_market_order_acks: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let orderbook_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&orderbook_delta).unwrap();

    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut market_order, account_id);

    // Verify OrderAccepted is generated before OrderFilled
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);

    let accepted = match saved_messages.first().unwrap() {
        OrderEventAny::Accepted(a) => a,
        other => panic!("Expected OrderAccepted, was {other:?}"),
    };
    assert_eq!(accepted.client_order_id, market_order.client_order_id());

    let filled = match saved_messages.get(1).unwrap() {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected OrderFilled, was {other:?}"),
    };
    assert_eq!(filled.client_order_id, market_order.client_order_id());
    assert_eq!(filled.last_px, Price::from("1500.00"));
    assert_eq!(filled.last_qty, Quantity::from("1.000"));
}

#[rstest]
fn test_market_order_with_protection_and_acks_generates_accepted_then_filled(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig::builder()
        .use_market_order_acks(true)
        .price_protection_points(600_u32)
        .build();

    let mut engine =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let orderbook_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&orderbook_delta).unwrap();

    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut market_order, account_id);

    // Protection is computed at fill time (trigger-time semantics), so no OrderUpdated event
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);

    let accepted = match saved_messages.first().unwrap() {
        OrderEventAny::Accepted(a) => a,
        other => panic!("Expected OrderAccepted, was {other:?}"),
    };
    assert_eq!(accepted.client_order_id, market_order.client_order_id());

    let filled = match saved_messages.get(1).unwrap() {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected OrderFilled, was {other:?}"),
    };
    assert_eq!(filled.client_order_id, market_order.client_order_id());
}

#[rstest]
fn test_process_limit_post_only_order_that_would_be_a_taker(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();

    // Create a post-only limit buy order with price above 1500.00
    // that would match the existing sell order and be a taker
    let mut post_only_limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1501.00"))
        .quantity(Quantity::from("1.000"))
        .post_only(true)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();

    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();
    engine_l2.process_order(&mut post_only_limit_order, account_id);

    // Test that one Order rejected event was generated
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let first_message = saved_messages.first().unwrap();
    let rejected = match first_message {
        OrderEventAny::Rejected(rejected) => rejected,
        _ => panic!("Expected OrderRejected event in first message"),
    };

    assert_eq!(saved_messages.len(), 1);
    assert_eq!(first_message.event_type(), OrderEventType::Rejected);
    assert_eq!(
        rejected.reason,
        Ustr::from(
            "POST_ONLY LIMIT BUY order limit px of 1501.00 would have been a TAKER: bid=None, ask=1500.00"
        )
    );
    assert!(
        rejected.due_post_only,
        "due_post_only should be set for post-only rejections"
    );
}

#[rstest]
fn test_l2_delete_final_ask_does_not_fill_resting_bid_from_stale_touch(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let resting_bid_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut resting_bid = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(resting_bid_id)
        .submit(true)
        .build();
    engine.process_order(&mut resting_bid, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    process_stale_ask_deletion(&mut engine, instrument_eth_usdt.id());

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert!(
        saved_messages.is_empty(),
        "deleting the final ask must not fill from a stale touch, was {saved_messages:?}",
    );
    assert!(engine.order_exists(resting_bid_id));
    assert_eq!(engine.best_ask_price(), None);
    assert_eq!(engine.get_core().ask, None);
}

#[rstest]
fn test_l2_delete_final_ask_does_not_trigger_stop_limit_from_stale_touch(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let stop_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut stop_order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1500.00"))
        .price(Price::from("1490.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(stop_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut stop_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    process_stale_ask_deletion(&mut engine, instrument_eth_usdt.id());

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let resting = engine
        .get_core()
        .get_order(stop_order_id)
        .copied()
        .expect("stop-limit should remain in the matching core");
    assert!(
        saved_messages.is_empty(),
        "deleting the final ask must not trigger from a stale touch, was {saved_messages:?}",
    );
    assert_eq!(resting.trigger_price, Some(Price::from("1500.00")));
    assert_eq!(resting.limit_price, Some(Price::from("1490.00")));
    assert_eq!(engine.best_ask_price(), None);
    assert_eq!(engine.get_core().ask, None);
}

fn process_stale_ask_deletion(engine: &mut OrderMatchingEngine, instrument_id: InstrumentId) {
    // While paused, publish an opposing touch. The iteration cannot match,
    // but its final synchronization stores the ask in the matching core.
    engine.process_status(MarketStatusAction::Pause);
    let add_ask = OrderBookDeltaTestBuilder::new(instrument_id)
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .sequence(1)
        .build();
    engine.process_order_book_delta(&add_ask).unwrap();
    assert_eq!(engine.get_core().ask, Some(Price::from("1500.00")));

    // Reopen without iterating, then delete the final ask. The delete invokes
    // one iteration and must clear the stale ask before matching.
    engine.process_status(MarketStatusAction::Trading);
    let delete_ask = OrderBookDeltaTestBuilder::new(instrument_id)
        .book_action(BookAction::Delete)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("0.000"),
            1,
        ))
        .sequence(2)
        .build();
    engine.process_order_book_delta(&delete_ask).unwrap();
}

#[rstest]
fn test_process_limit_order_not_matched_and_canceled_fok_order(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    // Create limit order which is below currently supplied liquidity and ask
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .time_in_force(TimeInForce::Fok)
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();
    engine_l2.process_order(&mut limit_order, account_id);

    // Check we have received OrderAccepted and then OrderCanceled event
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    let event2 = saved_messages.get(1).unwrap();
    let rejected = match event2 {
        OrderEventAny::Canceled(canceled) => canceled,
        _ => panic!("Expected OrderCanceled event in second message"),
    };

    assert_eq!(saved_messages.len(), 2);
    assert_eq!(accepted.client_order_id, client_order_id);
    assert_eq!(rejected.client_order_id, client_order_id);
}

#[rstest]
#[case(TimeInForce::Ioc)]
#[case(TimeInForce::Fok)]
fn test_process_limit_order_without_immediate_match_cancels(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    #[case] time_in_force: TimeInForce,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .time_in_force(time_in_force)
        .client_order_id(client_order_id)
        .build();

    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();
    engine_l2.process_order(&mut limit_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let accepted = match saved_messages.first().unwrap() {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    let canceled = match saved_messages.get(1).unwrap() {
        OrderEventAny::Canceled(canceled) => canceled,
        _ => panic!("Expected OrderCanceled event in second message"),
    };

    assert_eq!(saved_messages.len(), 2);
    assert_eq!(accepted.client_order_id, client_order_id);
    assert_eq!(canceled.client_order_id, client_order_id);
    assert_eq!(canceled.venue_order_id, Some(accepted.venue_order_id));
}

#[rstest]
fn test_process_limit_order_passive_caches_no_liquidity_side(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .build();

    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();
    engine_l2.process_order(&mut limit_order, account_id);

    let cache = cache.borrow();
    let cached = cache.order(&client_order_id).unwrap();
    assert_eq!(
        cached.liquidity_side(),
        Some(LiquiditySide::NoLiquiditySide)
    );
    assert!(engine_l2.order_exists(client_order_id));
}

#[rstest]
fn test_process_order_ignores_order_missing_from_cache(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .build();

    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();
    engine_l2.engine.process_order(&mut limit_order, account_id);

    assert!(get_order_event_handler_messages(&order_event_handler).is_empty());
    assert!(!engine_l2.order_exists(client_order_id));
    assert!(!cache.borrow().order_exists(&client_order_id));
}

#[rstest]
fn test_accept_order_released_dispatches_and_registers(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .emulation_trigger(TriggerType::Default)
        .client_order_id(client_order_id)
        .build();

    // Drive the order through `Emulated` -> `Released` so it arrives at the
    // matching engine in a status that has no transition into `Accepted`.
    let trader_id = limit_order.trader_id();
    let strategy_id = limit_order.strategy_id();
    let instrument_id = limit_order.instrument_id();
    limit_order
        .apply(OrderEventAny::Emulated(build_order_emulated(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
        )))
        .unwrap();
    limit_order
        .apply(OrderEventAny::Released(build_order_released(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            Price::from("1495.00"),
        )))
        .unwrap();
    assert_eq!(limit_order.status(), OrderStatus::Released);

    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();
    engine_l2.process_order(&mut limit_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let accepted_count = saved_messages
        .iter()
        .filter(|e| matches!(e, OrderEventAny::Accepted(_)))
        .count();
    assert_eq!(
        accepted_count, 1,
        "Released order should still dispatch OrderAccepted",
    );
    assert!(
        engine_l2.order_exists(client_order_id),
        "Released order should register with the matching core",
    );
}

#[rstest]
fn test_process_limit_order_matched_immediate_fill(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1501.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();
    engine_l2.process_order(&mut limit_order, account_id);

    // Check we have received first OrderAccepted and then OrderFilled event
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    let event2 = saved_messages.get(1).unwrap();
    let fill = match event2 {
        OrderEventAny::Filled(fill) => fill,
        _ => panic!("Expected OrderFilled event in second message"),
    };

    assert_eq!(saved_messages.len(), 2);
    assert_eq!(accepted.client_order_id, client_order_id);
    assert_eq!(fill.client_order_id, client_order_id);
    assert_eq!(fill.last_px, Price::from("1500.00"));
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
}

#[rstest]
fn test_process_stop_market_order_triggered_rejected(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    // Create order matching engine which rejects stop orders
    let engine_config = OrderMatchingEngineConfig {
        reject_stop_orders: true,
        ..Default::default()
    };
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        None,
        None,
        Some(engine_config),
    );

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    // Create but stop market order, which is triggered (price of 1495 is below current ask of 1500)
    let mut stop_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();
    engine_l2.process_order(&mut stop_order, account_id);

    // Check we have received OrderRejected event
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let event = saved_messages.first().unwrap();
    let rejected = match event {
        OrderEventAny::Rejected(rejected) => rejected,
        _ => panic!("Expected OrderRejected event in first message"),
    };

    assert_eq!(saved_messages.len(), 1);
    assert_eq!(rejected.client_order_id, client_order_id);
    assert_eq!(
        rejected.reason,
        Ustr::from(
            "STOP_MARKET BUY order stop px of 1495.00 was in the market: bid=None, ask=1500.00, but rejected because of configuration"
        )
    );
}

#[rstest]
fn test_process_stop_market_order_valid_trigger_filled(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    // Create but stop market order, which is triggered (price of 1495 is below current ask of 1500)
    let mut stop_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();
    engine_l2.process_order(&mut stop_order, account_id);

    // Check we have received OrderFilled event
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fill = saved_messages.first().unwrap();
    let fill = match fill {
        OrderEventAny::Filled(fill) => fill,
        _ => panic!("Expected OrderFilled event in first message"),
    };

    assert_eq!(saved_messages.len(), 1);
    assert_eq!(fill.client_order_id, client_order_id);
    assert_eq!(fill.last_px, Price::from("1500.00"));
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
}

#[rstest]
fn test_process_stop_market_order_valid_not_triggered_accepted(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    // Create but stop market order, which is not triggered (price of 1505 is above current ask of 1500)
    let mut stop_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1505.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();
    engine_l2.process_order(&mut stop_order, account_id);

    // Check we have received OrderAccepted event
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let event = saved_messages.first().unwrap();
    let accepted = match event {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };

    assert_eq!(saved_messages.len(), 1);
    assert_eq!(accepted.client_order_id, client_order_id);
}

#[rstest]
#[case::stop_market(OrderType::StopMarket, Some(Price::from("1500.00")))]
#[case::market_if_touched(OrderType::MarketIfTouched, Some(Price::from("1500.00")))]
#[case::stop_market_without_last(OrderType::StopMarket, None)]
fn test_last_price_stop_style_order_waits_for_trade(
    #[case] order_type: OrderType,
    #[case] initial_last: Option<Price>,
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let (trigger_price, crossed_bid, crossed_ask, aggressor_side) = match order_type {
        OrderType::StopMarket => (
            Price::from("1505.00"),
            Price::from("1504.00"),
            Price::from("1506.00"),
            AggressorSide::Buy,
        ),
        OrderType::MarketIfTouched => (
            Price::from("1495.00"),
            Price::from("1494.00"),
            Price::from("1495.00"),
            AggressorSide::Sell,
        ),
        _ => unreachable!("unsupported stop-style order type: {order_type}"),
    };

    let mut engine = get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, None);

    if let Some(initial_last) = initial_last {
        let initial_trade = TradeTick::new(
            instrument_eth_usdt.id(),
            initial_last,
            Quantity::from("1.000"),
            AggressorSide::NoAggressor,
            TradeId::new("initial"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );
        engine.process_trade_tick(&initial_trade);
    }
    let crossed_quote_at_submit = QuoteTick::new(
        instrument_eth_usdt.id(),
        crossed_bid,
        crossed_ask,
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_quote_tick(&crossed_quote_at_submit);

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(trigger_price)
        .trigger_type(TriggerType::LastPrice)
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);

    let submission_events = get_order_event_handler_messages(&order_event_handler);

    assert_eq!(submission_events.len(), 1);
    assert!(matches!(
        submission_events.first(),
        Some(OrderEventAny::Accepted(accepted)) if accepted.client_order_id == client_order_id
    ));
    assert!(engine.order_exists(client_order_id));

    clear_order_event_handler_messages(&order_event_handler);
    let initial_quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1499.00"),
        Price::from("1501.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::from(3),
        UnixNanos::from(3),
    );
    engine.process_quote_tick(&initial_quote);

    let crossed_quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        crossed_bid,
        crossed_ask,
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::from(4),
        UnixNanos::from(4),
    );
    engine.process_quote_tick(&crossed_quote);

    assert!(get_order_event_handler_messages(&order_event_handler).is_empty());
    assert!(engine.order_exists(client_order_id));

    let modify = ModifyOrder::new(
        order.trader_id(),
        Some(ClientId::from("CLIENT-001")),
        order.strategy_id(),
        instrument_eth_usdt.id(),
        client_order_id,
        order.venue_order_id(),
        None,
        None,
        Some(trigger_price),
        UUID4::new(),
        UnixNanos::from(5),
        None,
        None,
    );
    engine.process_modify(&modify, account_id);

    let modify_events = get_order_event_handler_messages(&order_event_handler);
    let updated = match modify_events.first() {
        Some(OrderEventAny::Updated(updated)) => updated,
        event => panic!("Expected OrderUpdated event, was {event:?}"),
    };

    assert_eq!(modify_events.len(), 1);
    assert_eq!(updated.client_order_id, client_order_id);
    assert_eq!(updated.trigger_price, Some(trigger_price));
    assert!(engine.order_exists(client_order_id));

    clear_order_event_handler_messages(&order_event_handler);
    let trigger_trade = TradeTick::new(
        instrument_eth_usdt.id(),
        trigger_price,
        Quantity::from("1.000"),
        aggressor_side,
        TradeId::new("trigger"),
        UnixNanos::from(6),
        UnixNanos::from(6),
    );
    engine.process_trade_tick(&trigger_trade);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fill = saved_messages
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .expect("Expected LAST_PRICE trade to fill the stop-style order");

    assert_eq!(fill.client_order_id, client_order_id);
    assert!(!engine.order_exists(client_order_id));
}

#[rstest]
fn test_process_stop_limit_order_triggered_not_filled(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        ..Default::default()
    };

    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache),
        None,
        Some(config),
    );

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    // Create but stop limit order, which is triggered (price of 1495 is below current ask of 1500)
    // but price of 1490 it's not immediately filled.
    let mut stop_order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1495.00"))
        .price(Price::from("1490.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();
    engine_l2.process_order(&mut stop_order, account_id);

    // Check we have received OrderAccepted and OrderTriggered
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    let event2 = saved_messages.get(1).unwrap();
    let triggered = match event2 {
        OrderEventAny::Triggered(triggered) => triggered,
        _ => panic!("Expected OrderTriggered event in second message"),
    };

    assert_eq!(saved_messages.len(), 2);
    assert_eq!(accepted.client_order_id, client_order_id);
    assert_eq!(triggered.client_order_id, client_order_id);

    let resting = engine_l2
        .get_core()
        .get_order(client_order_id)
        .copied()
        .expect("triggered stop-limit should rest in the core");
    assert_eq!(resting.trigger_price, None);
    assert_eq!(resting.limit_price, Some(Price::from("1490.00")));

    clear_order_event_handler_messages(&order_event_handler);
    let matching_ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1489.00"),
            Quantity::from("1.000"),
            2,
        ))
        .build();
    engine_l2.process_order_book_delta(&matching_ask).unwrap();

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fill = saved_messages
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .expect("triggered stop-limit should fill as a limit after the ask crosses");
    assert_eq!(fill.client_order_id, client_order_id);
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
}

fn order_event_types(
    event_handler: &TypedIntoMessageSavingHandler<OrderEventAny>,
) -> Vec<OrderEventType> {
    get_order_event_handler_messages(event_handler)
        .iter()
        .map(OrderEventAny::event_type)
        .collect()
}

fn cached_order_status(cache: &Rc<RefCell<Cache>>, client_order_id: ClientOrderId) -> OrderStatus {
    cache.borrow().order(&client_order_id).unwrap().status()
}

// Sets the market of an L1 engine: a quote, then optionally a trade at `last`
fn set_l1_market(
    engine: &mut CachingEngine,
    instrument_id: InstrumentId,
    bid: &str,
    ask: &str,
    last: Option<&str>,
    ts: u64,
) {
    let quote = QuoteTick::new(
        instrument_id,
        Price::from(bid),
        Price::from(ask),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::from(ts),
        UnixNanos::from(ts),
    );
    engine.process_quote_tick(&quote);

    if let Some(last) = last {
        let trade = TradeTick::new(
            instrument_id,
            Price::from(last),
            Quantity::from("1.000"),
            AggressorSide::Sell,
            TradeId::new(format!("T-{ts}")),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        );
        engine.process_trade_tick(&trade);
    }
}

// Sets an L2 market of one bid and one ask level
fn set_l2_market(engine: &mut CachingEngine, instrument_id: InstrumentId, bid: &str, ask: &str) {
    for (side, price, order_id) in [(OrderSide::Buy, bid, 1), (OrderSide::Sell, ask, 2)] {
        let delta = OrderBookDeltaTestBuilder::new(instrument_id)
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                side,
                Price::from(price),
                Quantity::from("1.000"),
                order_id,
            ))
            .build();
        engine.process_order_book_delta(&delta).unwrap();
    }
}

// Prints a trade, which sets the last price and fires the triggers that watch it
fn trade_at(engine: &mut CachingEngine, instrument_id: InstrumentId, price: &str, ts: u64) {
    let trade = TradeTick::new(
        instrument_id,
        Price::from(price),
        Quantity::from("1.000"),
        AggressorSide::Sell,
        TradeId::new(format!("T-{ts}")),
        UnixNanos::from(ts),
        UnixNanos::from(ts),
    );
    engine.process_trade_tick(&trade);
}

// Adds liquidity that crosses the limit of a triggered order of this side
fn cross_limit(engine: &mut CachingEngine, instrument_id: InstrumentId, side: OrderSide) {
    let (book_side, price) = match side {
        OrderSide::Buy => (OrderSide::Sell, "1489.00"),
        _ => (OrderSide::Buy, "1499.00"),
    };
    let delta = OrderBookDeltaTestBuilder::new(instrument_id)
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            book_side,
            Price::from(price),
            Quantity::from("1.000"),
            3,
        ))
        .build();
    engine.process_order_book_delta(&delta).unwrap();
}

fn build_triggered_order(
    order_type: OrderType,
    side: OrderSide,
    instrument_id: InstrumentId,
    trigger_price: &str,
    limit_price: &str,
    time_in_force: TimeInForce,
) -> OrderAny {
    OrderTestBuilder::new(order_type)
        .instrument_id(instrument_id)
        .side(side)
        .trigger_price(Price::from(trigger_price))
        .trigger_type(TriggerType::LastPrice)
        .price(Price::from(limit_price))
        .quantity(Quantity::from("1.000"))
        .time_in_force(time_in_force)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build()
}

// The trigger step stamps the Triggered and the Canceled event with one instant
fn assert_triggered_and_canceled_at_one_instant(
    event_handler: &TypedIntoMessageSavingHandler<OrderEventAny>,
) {
    let messages = get_order_event_handler_messages(event_handler);
    let instant = |event_type: OrderEventType| {
        messages
            .iter()
            .find(|event| event.event_type() == event_type)
            .map_or_else(
                || panic!("no {event_type:?} event in {messages:?}"),
                OrderEventAny::ts_event,
            )
    };
    assert_eq!(
        instant(OrderEventType::Triggered),
        instant(OrderEventType::Canceled)
    );
}

// An L2 market with the book at 1490 / 1500. Trade execution is off, so a print only sets the last
// price (inside the touch here) and fires the triggers that watch it. With trade execution a print
// also moves bid and ask to its price, which is itself liquidity at the trigger: a LimitIfTouched
// buy (trigger <= limit) would be marketable the moment it triggers and fill.
fn last_price_stop_engine(
    instrument: &InstrumentAny,
) -> (
    CachingEngine,
    Rc<RefCell<Cache>>,
    TypedIntoMessageSavingHandler<OrderEventAny>,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        trade_execution: false,
        ..Default::default()
    };
    let mut engine = get_order_matching_engine_l2(
        instrument.clone(),
        None,
        Some(cache.clone()),
        None,
        Some(config),
    );
    set_l2_market(&mut engine, instrument.id(), "1490.00", "1500.00");
    (engine, cache, order_event_handler)
}

// Each case is a triggered limit whose limit stays off the market: (kind, side, trigger, limit,
// last before the trigger, last that triggers). StopLimit triggers through the trigger price and
// LimitIfTouched back to it, and LimitIfTouched needs trigger <= limit on a buy, >= on a sell.
// The orders trigger on the last price, since the touch does not move with it
#[rstest]
#[case::buy_stop_limit(OrderType::StopLimit, OrderSide::Buy, ("1495.00", "1492.00"), "1496.00")]
#[case::buy_limit_if_touched(
    OrderType::LimitIfTouched,
    OrderSide::Buy,
    ("1495.00", "1495.00"),
    "1494.00"
)]
#[case::sell_stop_limit(OrderType::StopLimit, OrderSide::Sell, ("1495.00", "1498.00"), "1494.00")]
#[case::sell_limit_if_touched(
    OrderType::LimitIfTouched,
    OrderSide::Sell,
    ("1495.00", "1495.00"),
    "1496.00"
)]
fn test_triggered_limit_style_immediate_order_not_matched_is_canceled_at_submission(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] order_type: OrderType,
    #[case] side: OrderSide,
    #[case] prices: (&str, &str),
    #[case] triggering_last: &str,
    #[values(TimeInForce::Ioc, TimeInForce::Fok)] time_in_force: TimeInForce,
) {
    let (trigger_price, limit_price) = prices;
    let instrument_id = instrument_eth_usdt.id();
    let (mut engine, cache, order_event_handler) = last_price_stop_engine(&instrument_eth_usdt);
    trade_at(&mut engine, instrument_id, triggering_last, 3);

    let mut order = build_triggered_order(
        order_type,
        side,
        instrument_id,
        trigger_price,
        limit_price,
        time_in_force,
    );
    let client_order_id = order.client_order_id();
    engine.process_order(&mut order, account_id);

    assert_eq!(
        order_event_types(&order_event_handler),
        vec![
            OrderEventType::Accepted,
            OrderEventType::Triggered,
            OrderEventType::Canceled
        ],
    );
    assert_triggered_and_canceled_at_one_instant(&order_event_handler);
    assert!(!engine.order_exists(client_order_id));
    assert_eq!(
        cached_order_status(&cache, client_order_id),
        OrderStatus::Canceled
    );

    // Liquidity that later crosses the limit finds nothing to fill
    clear_order_event_handler_messages(&order_event_handler);
    cross_limit(&mut engine, instrument_id, side);

    assert!(order_event_types(&order_event_handler).is_empty());
}

// The same orders accepted untriggered, then triggered by a later print that leaves the touch
// away from the limit
#[rstest]
#[case::buy_stop_limit(
    OrderType::StopLimit,
    OrderSide::Buy,
    ("1495.00", "1492.00"),
    ("1493.00", "1496.00")
)]
#[case::buy_limit_if_touched(
    OrderType::LimitIfTouched,
    OrderSide::Buy,
    ("1495.00", "1495.00"),
    ("1498.00", "1494.00")
)]
#[case::sell_stop_limit(
    OrderType::StopLimit,
    OrderSide::Sell,
    ("1495.00", "1498.00"),
    ("1496.00", "1494.00")
)]
#[case::sell_limit_if_touched(
    OrderType::LimitIfTouched,
    OrderSide::Sell,
    ("1495.00", "1495.00"),
    ("1493.00", "1496.00")
)]
fn test_triggered_limit_style_immediate_order_not_matched_is_canceled_when_triggered_later(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] order_type: OrderType,
    #[case] side: OrderSide,
    #[case] prices: (&str, &str),
    #[case] lasts: (&str, &str),
    #[values(TimeInForce::Ioc, TimeInForce::Fok)] time_in_force: TimeInForce,
) {
    let (trigger_price, limit_price) = prices;
    let (last_before, triggering_last) = lasts;
    let instrument_id = instrument_eth_usdt.id();
    let (mut engine, cache, order_event_handler) = last_price_stop_engine(&instrument_eth_usdt);
    trade_at(&mut engine, instrument_id, last_before, 3);

    let mut order = build_triggered_order(
        order_type,
        side,
        instrument_id,
        trigger_price,
        limit_price,
        time_in_force,
    );
    let client_order_id = order.client_order_id();
    engine.process_order(&mut order, account_id);

    assert_eq!(
        order_event_types(&order_event_handler),
        vec![OrderEventType::Accepted]
    );
    assert!(engine.order_exists(client_order_id));

    clear_order_event_handler_messages(&order_event_handler);
    trade_at(&mut engine, instrument_id, triggering_last, 4);

    assert_eq!(
        order_event_types(&order_event_handler),
        vec![OrderEventType::Triggered, OrderEventType::Canceled],
    );
    assert_triggered_and_canceled_at_one_instant(&order_event_handler);
    assert!(!engine.order_exists(client_order_id));
    assert_eq!(
        cached_order_status(&cache, client_order_id),
        OrderStatus::Canceled
    );

    // Liquidity that later crosses the limit finds nothing to fill
    clear_order_event_handler_messages(&order_event_handler);
    cross_limit(&mut engine, instrument_id, side);

    assert!(order_event_types(&order_event_handler).is_empty());
}

// The cancel is the one an unmatched plain IOC limit gets, so it cascades to the linked leg of a
// one-updates-other pair, as a protective order beside an immediate close relies on
#[rstest]
fn test_triggered_limit_style_immediate_order_cancel_cascades_to_ouo_sibling(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(TimeInForce::Ioc, TimeInForce::Fok)] time_in_force: TimeInForce,
) {
    let instrument_id = instrument_eth_usdt.id();
    let (mut engine, cache, order_event_handler) = last_price_stop_engine(&instrument_eth_usdt);
    trade_at(&mut engine, instrument_id, "1496.00", 3);

    let stop_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let sibling_id = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut sibling = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .price(Price::from("1600.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(sibling_id)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![stop_id])
        .submit(true)
        .build();
    let mut stop = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1495.00"))
        .trigger_type(TriggerType::LastPrice)
        .price(Price::from("1492.00"))
        .quantity(Quantity::from("1.000"))
        .time_in_force(time_in_force)
        .client_order_id(stop_id)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![sibling_id])
        .submit(true)
        .build();
    // Linked orders are in the cache before either reaches the engine
    cache_order(&cache, &stop);
    engine.process_order(&mut sibling, account_id);
    clear_order_event_handler_messages(&order_event_handler);
    engine.process_order(&mut stop, account_id);

    let events: Vec<_> = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .map(|event| (event.event_type(), event.client_order_id()))
        .collect();
    assert_eq!(
        events,
        vec![
            (OrderEventType::Accepted, stop_id),
            (OrderEventType::Triggered, stop_id),
            (OrderEventType::Canceled, stop_id),
            (OrderEventType::Canceled, sibling_id),
        ],
    );
    assert!(!engine.order_exists(stop_id));
    assert!(!engine.order_exists(sibling_id));
    assert_eq!(
        cached_order_status(&cache, sibling_id),
        OrderStatus::Canceled
    );
}

// A trailing stop activates at the market and its trigger materializes one tick away. The
// limit sits on the far side of the market from the trigger, so it can never match
#[rstest]
#[case::buy(OrderSide::Buy, "1400.00", ("1499.00", "1500.00"), ("1500.00", "1502.00"))]
#[case::sell(OrderSide::Sell, "1600.00", ("1499.00", "1500.00"), ("1497.00", "1500.00"))]
fn test_triggered_trailing_stop_limit_immediate_order_not_matched_is_canceled(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] side: OrderSide,
    #[case] limit_price: &str,
    #[case] activation_market: (&str, &str),
    #[case] triggering_market: (&str, &str),
    #[values(TimeInForce::Ioc, TimeInForce::Fok)] time_in_force: TimeInForce,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );
    let (bid, ask) = activation_market;
    set_l1_market(&mut engine, instrument_eth_usdt.id(), bid, ask, None, 3);

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut order = OrderTestBuilder::new(OrderType::TrailingStopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .price(Price::from(limit_price))
        .quantity(Quantity::from("1.000"))
        .trailing_offset(dec!(1))
        .limit_offset(dec!(1))
        .trailing_offset_type(TrailingOffsetType::Price)
        .time_in_force(time_in_force)
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);

    assert_eq!(
        order_event_types(&order_event_handler),
        vec![OrderEventType::Accepted, OrderEventType::Updated],
    );
    assert!(engine.order_exists(client_order_id));

    // The first market update after submission activates the trailing stop
    let (bid, ask) = activation_market;
    set_l1_market(&mut engine, instrument_eth_usdt.id(), bid, ask, None, 4);

    // The market then reaches the materialized trigger
    clear_order_event_handler_messages(&order_event_handler);
    let (bid, ask) = triggering_market;
    set_l1_market(&mut engine, instrument_eth_usdt.id(), bid, ask, None, 5);

    assert_eq!(
        order_event_types(&order_event_handler),
        vec![OrderEventType::Triggered, OrderEventType::Canceled],
    );
    assert_triggered_and_canceled_at_one_instant(&order_event_handler);
    assert!(!engine.order_exists(client_order_id));
    assert_eq!(
        cached_order_status(&cache, client_order_id),
        OrderStatus::Canceled
    );
}

// Control: the same triggered, unmatched limit keeps resting under every non-immediate time in
// force, and fills once liquidity reaches it
#[rstest]
#[case::buy_stop_limit(OrderType::StopLimit, OrderSide::Buy, ("1495.00", "1492.00"), "1496.00")]
#[case::buy_limit_if_touched(
    OrderType::LimitIfTouched,
    OrderSide::Buy,
    ("1495.00", "1495.00"),
    "1494.00"
)]
#[case::sell_stop_limit(OrderType::StopLimit, OrderSide::Sell, ("1495.00", "1498.00"), "1494.00")]
#[case::sell_limit_if_touched(
    OrderType::LimitIfTouched,
    OrderSide::Sell,
    ("1495.00", "1495.00"),
    "1496.00"
)]
fn test_triggered_limit_style_order_not_matched_rests_unless_immediate(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] order_type: OrderType,
    #[case] side: OrderSide,
    #[case] prices: (&str, &str),
    #[case] triggering_last: &str,
    #[values(TimeInForce::Gtc, TimeInForce::Day)] time_in_force: TimeInForce,
) {
    let (trigger_price, limit_price) = prices;
    let instrument_id = instrument_eth_usdt.id();
    let (mut engine, _cache, order_event_handler) = last_price_stop_engine(&instrument_eth_usdt);
    trade_at(&mut engine, instrument_id, triggering_last, 3);

    let mut order = build_triggered_order(
        order_type,
        side,
        instrument_id,
        trigger_price,
        limit_price,
        time_in_force,
    );
    let client_order_id = order.client_order_id();
    engine.process_order(&mut order, account_id);

    assert_eq!(
        order_event_types(&order_event_handler),
        vec![OrderEventType::Accepted, OrderEventType::Triggered],
    );
    assert!(engine.order_exists(client_order_id));

    clear_order_event_handler_messages(&order_event_handler);
    cross_limit(&mut engine, instrument_id, side);

    assert_eq!(
        order_event_types(&order_event_handler),
        vec![OrderEventType::Filled]
    );
}

// Characterization: a marketable limit with only half of the quantity available follows the
// immediate-order rule of the fill path, as it does for a plain limit
#[rstest]
#[case::stop_limit(OrderType::StopLimit, "1495.00")]
#[case::limit_if_touched(OrderType::LimitIfTouched, "1500.00")]
fn test_triggered_limit_style_partial_match_follows_immediate_order_rule(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] order_type: OrderType,
    #[case] trigger_price: &str,
    #[values(TimeInForce::Ioc, TimeInForce::Fok)] time_in_force: TimeInForce,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        ..Default::default()
    };
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache),
        None,
        Some(config),
    );
    let ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("0.500"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&ask).unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from(trigger_price))
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .time_in_force(time_in_force)
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut order, account_id);

    let filled_quantities = |handler: &TypedIntoMessageSavingHandler<OrderEventAny>| {
        get_order_event_handler_messages(handler)
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill.last_qty),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    if time_in_force == TimeInForce::Ioc {
        assert_eq!(
            order_event_types(&order_event_handler),
            vec![
                OrderEventType::Accepted,
                OrderEventType::Triggered,
                OrderEventType::Filled,
                OrderEventType::Canceled,
            ],
        );
        assert_eq!(
            filled_quantities(&order_event_handler),
            vec![Quantity::from("0.500")]
        );
    } else {
        assert_eq!(
            order_event_types(&order_event_handler),
            vec![
                OrderEventType::Accepted,
                OrderEventType::Triggered,
                OrderEventType::Canceled,
            ],
        );
    }
    assert!(!engine_l2.order_exists(client_order_id));

    if time_in_force == TimeInForce::Fok {
        // The canceled FOK order consumed nothing: a later order still sees the full level
        clear_order_event_handler_messages(&order_event_handler);
        let mut later = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_eth_usdt.id())
            .side(OrderSide::Buy)
            .price(Price::from("1500.00"))
            .quantity(Quantity::from("0.500"))
            .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
            .submit(true)
            .build();
        engine_l2.process_order(&mut later, account_id);

        assert_eq!(
            filled_quantities(&order_event_handler),
            vec![Quantity::from("0.500")]
        );
    }
}

// A maker-inside triggered buy (trigger > limit > ask) with a fill model that refuses maker fills
// at the limit (prob_fill_on_limit 0.0). The maker fill-model gate only refuses a fill when the
// order is at its limit, which needs `last == limit` (trade data) or `bid == limit` (quotes). At a
// trigger step maker-inside rules both out: a buy stop fires on `last >= trigger > limit`, and
// `bid <= ask < limit`. So the gate is never consulted, the order takes the ordinary fill path
// and an immediate order cannot be left resting by it. Here the print at 1010 fires the stop
// and the order fills against the ask.
#[rstest]
fn test_triggered_maker_inside_immediate_order_never_reaches_limit_fill_gate(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(TimeInForce::Ioc, TimeInForce::Fok)] time_in_force: TimeInForce,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        FillModelAny::Default(DefaultFillModel::new(0.0, 0.0, Some(42)).unwrap()).into(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig {
            trade_execution: true,
            reject_stop_orders: false,
            ..Default::default()
        },
    );
    let mut engine = CachingEngine {
        engine,
        cache: cache.clone(),
    };
    set_l1_market(
        &mut engine,
        instrument_eth_usdt.id(),
        "1000.00",
        "1004.00",
        None,
        3,
    );

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1010.00"))
        .trigger_type(TriggerType::LastPrice)
        .price(Price::from("1005.00"))
        .quantity(Quantity::from("1.000"))
        .time_in_force(time_in_force)
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);

    assert_eq!(
        order_event_types(&order_event_handler),
        vec![OrderEventType::Accepted]
    );

    clear_order_event_handler_messages(&order_event_handler);
    set_l1_market(
        &mut engine,
        instrument_eth_usdt.id(),
        "1000.00",
        "1004.00",
        Some("1010.00"),
        4,
    );

    assert_eq!(
        order_event_types(&order_event_handler),
        vec![OrderEventType::Triggered, OrderEventType::Filled],
    );
    assert!(!engine.order_exists(client_order_id));
    assert!(cache.borrow().order(&client_order_id).unwrap().is_closed());
}

#[rstest]
fn test_process_stop_limit_order_triggered_filled(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    // Create but stop limit order, which is triggered (price of 1505 is above current ask of 1500)
    // and price 1502 is also above current ask of 1500 so it's immediately filled.
    let mut stop_order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1495.00"))
        .price(Price::from("1502.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();
    engine_l2.process_order(&mut stop_order, account_id);

    // Check we have received OrderAccepted, OrderTriggered, and finally OrderFilled event
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 3);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id);
    let event2 = saved_messages.get(1).unwrap();
    let order_triggered = match event2 {
        OrderEventAny::Triggered(triggered) => triggered,
        _ => panic!("Expected OrderTriggered event in second message"),
    };
    assert_eq!(order_triggered.client_order_id, client_order_id);
    let event3 = saved_messages.get(2).unwrap();
    let fill = match event3 {
        OrderEventAny::Filled(fill) => fill,
        _ => panic!("Expected OrderFilled event in third message"),
    };
    assert_eq!(fill.client_order_id, client_order_id);
    assert_eq!(fill.last_px, Price::from("1500.00"));
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
}

#[rstest]
fn test_passive_stop_limit_trigger_emits_triggered_before_fill(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("2.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&ask).unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut stop_limit = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1505.00"))
        .price(Price::from("1506.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut stop_limit, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1505.00"),
        Quantity::from("1.000"),
        AggressorSide::Buy,
        TradeId::new("trigger-1"),
        UnixNanos::from(2_u64),
        UnixNanos::from(2_u64),
    );
    engine_l2.process_trade_tick(&trade);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);

    let triggered = match saved_messages.first().unwrap() {
        OrderEventAny::Triggered(triggered) => triggered,
        other => panic!("Expected OrderTriggered event first, was {other:?}"),
    };
    let filled = match saved_messages.get(1).unwrap() {
        OrderEventAny::Filled(filled) => filled,
        other => panic!("Expected OrderFilled event second, was {other:?}"),
    };

    assert_eq!(triggered.client_order_id, client_order_id);
    assert_eq!(filled.client_order_id, client_order_id);
    assert_eq!(filled.liquidity_side, LiquiditySide::Taker);
}

#[rstest]
fn test_passive_post_only_stop_limit_rejected_when_triggered_as_taker(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("2.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&ask).unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut stop_limit = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1505.00"))
        .price(Price::from("1506.00"))
        .quantity(Quantity::from("1.000"))
        .post_only(true)
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut stop_limit, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1505.00"),
        Quantity::from("1.000"),
        AggressorSide::Buy,
        TradeId::new("trigger-1"),
        UnixNanos::from(2_u64),
        UnixNanos::from(2_u64),
    );
    engine_l2.process_trade_tick(&trade);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);

    let triggered = match saved_messages.first().unwrap() {
        OrderEventAny::Triggered(triggered) => triggered,
        other => panic!("Expected OrderTriggered event first, was {other:?}"),
    };
    let rejected = match saved_messages.get(1).unwrap() {
        OrderEventAny::Rejected(rejected) => rejected,
        other => panic!("Expected OrderRejected event second, was {other:?}"),
    };

    assert_eq!(triggered.client_order_id, client_order_id);
    assert_eq!(rejected.client_order_id, client_order_id);
    assert!(rejected.due_post_only);
    assert!(!engine_l2.order_exists(client_order_id));
}

#[rstest]
#[case::stop_limit(OrderType::StopLimit, "1495.00")]
#[case::limit_if_touched(OrderType::LimitIfTouched, "1500.00")]
fn test_immediate_post_only_limit_style_trigger_rejected_as_taker(
    #[case] order_type: OrderType,
    #[case] trigger_price: &str,
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("2.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&ask).unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from(trigger_price))
        .price(Price::from("1505.00"))
        .quantity(Quantity::from("1.000"))
        .post_only(true)
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 3);

    let accepted = match saved_messages.first().unwrap() {
        OrderEventAny::Accepted(accepted) => accepted,
        event => panic!("Expected OrderAccepted event first, was {event:?}"),
    };
    let triggered = match saved_messages.get(1).unwrap() {
        OrderEventAny::Triggered(triggered) => triggered,
        event => panic!("Expected OrderTriggered event second, was {event:?}"),
    };
    let rejected = match saved_messages.get(2).unwrap() {
        OrderEventAny::Rejected(rejected) => rejected,
        event => panic!("Expected OrderRejected event third, was {event:?}"),
    };

    assert_eq!(accepted.client_order_id, client_order_id);
    assert_eq!(triggered.client_order_id, client_order_id);
    assert_eq!(rejected.client_order_id, client_order_id);
    assert!(rejected.due_post_only);
    assert!(!engine_l2.order_exists(client_order_id));
}

#[rstest]
fn test_passive_stop_limit_rekeys_to_limit_after_trigger(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        ..Default::default()
    };

    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache),
        None,
        Some(config),
    );

    let ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("2.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&ask).unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut stop_limit = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1505.00"))
        .price(Price::from("1502.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut stop_limit, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1505.00"),
        Quantity::from("1.000"),
        AggressorSide::Buy,
        TradeId::new("trigger-1"),
        UnixNanos::from(2_u64),
        UnixNanos::from(2_u64),
    );
    engine_l2.process_trade_tick(&trade);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    assert!(matches!(
        saved_messages.first().unwrap(),
        OrderEventAny::Triggered(_)
    ));
    assert!(engine_l2.order_exists(client_order_id));
    clear_order_event_handler_messages(&order_event_handler);

    let bid = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("1499.00"),
            Quantity::from("1.000"),
            2,
        ))
        .ts_init(UnixNanos::from(3_u64))
        .build();
    engine_l2.process_order_book_delta(&bid).unwrap();

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let filled = match saved_messages.first().unwrap() {
        OrderEventAny::Filled(filled) => filled,
        other => panic!("Expected OrderFilled event after re-key, was {other:?}"),
    };

    assert_eq!(filled.client_order_id, client_order_id);
    assert_eq!(filled.liquidity_side, LiquiditySide::Maker);
}

#[rstest]
fn test_process_cancel_command_valid(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    // Create normal l2 engine without reject_stop_orders config param
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    // Create BUY LIMIT order below current ask, so it won't be filled
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    // Create cancel command for limit order above
    let cancel_command = CancelOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id,
        Some(VenueOrderId::from("V1")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );

    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();
    engine_l2.process_order(&mut limit_order, account_id);
    engine_l2.process_cancel(&cancel_command, account_id);

    // Check we have received OrderAccepted and then OrderCanceled event
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id);
    let event2 = saved_messages.get(1).unwrap();
    let canceled = match event2 {
        OrderEventAny::Canceled(canceled) => canceled,
        _ => panic!("Expected OrderCanceled event in second message"),
    };
    assert_eq!(canceled.client_order_id, client_order_id);
}

#[rstest]
fn test_process_cancel_command_order_not_found(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
) {
    // Create normal l2 engine without reject_stop_orders config param
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let account_id = AccountId::from("ACCOUNT-001");
    let cancel_command = CancelOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id,
        Some(VenueOrderId::from("V1")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );

    // Process cancel command for order which doesn't exists
    engine_l2.process_cancel(&cancel_command, account_id);

    // Check we have received OrderCancelRejected event
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let event = saved_messages.first().unwrap();
    let rejected = match event {
        OrderEventAny::CancelRejected(rejected) => rejected,
        _ => panic!("Expected OrderRejected event in first message"),
    };

    assert_eq!(rejected.causation_id, Some(cancel_command.command_id));
    assert_eq!(rejected.client_order_id, client_order_id);
    assert_eq!(
        rejected.reason,
        Ustr::from(format!("Order {client_order_id} not found").as_str())
    );
}

#[rstest]
fn test_process_cancel_pending_oto_child(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    engine_config: OrderMatchingEngineConfig,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        Some(engine_config),
    );

    let ask_delta = |price: &str| {
        OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Sell,
                Price::from(price),
                Quantity::from("10.000"),
                1,
            ))
            .build()
    };

    engine
        .process_order_book_delta(&ask_delta("1500.00"))
        .unwrap();
    let parent_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let child_id = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1400.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(parent_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let mut child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .price(Price::from("1600.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(child_id)
        .parent_order_id(parent_id)
        .submit(true)
        .build();
    cache_order(&cache, &child);
    engine.process_order(&mut parent, account_id);
    engine.process_order(&mut child, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    let cancel = CancelOrder::new(
        child.trader_id(),
        None,
        child.strategy_id(),
        instrument_eth_usdt.id(),
        child_id,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine.process_cancel(&cancel, child.account_id().unwrap());

    // The parent then fills, which must not activate the canceled child
    engine
        .process_order_book_delta(&ask_delta("1400.00"))
        .unwrap();

    let child_events: Vec<OrderEventType> = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .filter(|event| event.client_order_id() == child_id)
        .map(OrderEventAny::event_type)
        .collect();
    assert_eq!(child_events, vec![OrderEventType::Canceled]);
    assert_eq!(
        cache.borrow().order(&parent_id).unwrap().status(),
        OrderStatus::Filled
    );
    assert_eq!(
        cache.borrow().order(&child_id).unwrap().status(),
        OrderStatus::Canceled
    );
    assert!(!engine.order_exists(child_id));
}

#[rstest]
fn test_process_cancel_rejects_order_awaiting_venue_receipt(instrument_eth_usdt: InstrumentAny) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );
    let inflight_orders = InflightOrders::default();
    engine.set_inflight_orders(inflight_orders.clone());
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1400.00"))
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();
    let client_order_id = order.client_order_id();
    cache_order(&cache, &order);
    inflight_orders.insert(&TradingCommand::SubmitOrder(SubmitOrder::new(
        order.trader_id(),
        None,
        order.strategy_id(),
        order.instrument_id(),
        client_order_id,
        order.init_event().clone(),
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
    )));

    let cancel = CancelOrder::new(
        order.trader_id(),
        None,
        order.strategy_id(),
        instrument_eth_usdt.id(),
        client_order_id,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine.process_cancel(&cancel, order.account_id().unwrap());

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);

    let rejected = match saved_messages.first().unwrap() {
        OrderEventAny::CancelRejected(rejected) => rejected,
        other => panic!("Expected OrderCancelRejected, was {other:?}"),
    };

    assert_eq!(rejected.client_order_id, client_order_id);
    assert_eq!(
        rejected.reason,
        Ustr::from(format!("Order {client_order_id} not found").as_str())
    );
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Submitted
    );
}

#[rstest]
fn test_process_cancel_partially_filled_market_order(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );
    engine
        .process_order_book_delta(
            &OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
                .book_action(BookAction::Add)
                .book_order(BookOrder::new(
                    OrderSide::Sell,
                    Price::from("1500.00"),
                    Quantity::from("0.500"),
                    1,
                ))
                .build(),
        )
        .unwrap();
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    let client_order_id = order.client_order_id();
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::PartiallyFilled
    );
    clear_order_event_handler_messages(&order_event_handler);

    let cancel = CancelOrder::new(
        order.trader_id(),
        None,
        order.strategy_id(),
        instrument_eth_usdt.id(),
        client_order_id,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine.process_cancel(&cancel, order.account_id().unwrap());

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);

    let canceled = match saved_messages.first().unwrap() {
        OrderEventAny::Canceled(canceled) => canceled,
        other => panic!("Expected OrderCanceled, was {other:?}"),
    };

    assert_eq!(canceled.client_order_id, client_order_id);
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Canceled
    );
}

#[rstest]
fn test_process_cancel_all_command(instrument_eth_usdt: InstrumentAny) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    // Add SELL limit orderbook delta to have ask initialized
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // Create 3 limit orders which are not filled (2 from the same instrument and 1 from different instrument)
    // and update the cache
    // as orders opened from cancel_all command will be read from open_orders cache function
    let client_order_id_1 = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order_1 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id_1)
        .submit(true)
        .build();
    let account_id = limit_order_1.account_id().unwrap();
    cache
        .borrow_mut()
        .add_order(limit_order_1.clone(), None, None, false)
        .unwrap();
    engine_l2.process_order(&mut limit_order_1, account_id);

    let client_order_id_2 = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut limit_order_2 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1496.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id_2)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(limit_order_2.clone(), None, None, false)
        .unwrap();
    engine_l2.process_order(&mut limit_order_2, account_id);

    let client_order_id_3 = ClientOrderId::from("O-19700101-000000-001-001-3");
    let mut limit_order_3 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(InstrumentId::from("BTCUSDT-PERP.BINANCE")) // <-- Different instrument
        .side(OrderSide::Buy)
        .price(Price::from("1497.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id_3)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(limit_order_3.clone(), None, None, false)
        .unwrap();
    engine_l2.process_order(&mut limit_order_3, account_id);

    // Create cancel all order which related to only ETHUSDT-PERP.BINANCE instrument
    let cancel_all_command = CancelAllOrders::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        Some(OrderSide::Buy),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine_l2.process_cancel_all(&cancel_all_command, account_id);

    // Check we have received 3 OrderAccepted and 2 OrderCanceled events
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 5);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id_1);
    let event2 = saved_messages.get(1).unwrap();
    let accepted = match event2 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in second message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id_2);
    let event3 = saved_messages.get(2).unwrap();
    let accepted = match event3 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in third message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id_3);
    let event4 = saved_messages.get(3).unwrap();
    let canceled1 = match event4 {
        OrderEventAny::Canceled(canceled) => canceled,
        _ => panic!("Expected OrderCanceled event in fourth message"),
    };
    let event5 = saved_messages.get(4).unwrap();
    let canceled2 = match event5 {
        OrderEventAny::Canceled(canceled) => canceled,
        _ => panic!("Expected OrderCanceled event in fifth message"),
    };
    // Because of nondeterministic order of events we need to check both client order ids
    let ids = [canceled1.client_order_id, canceled2.client_order_id];
    assert!(ids.contains(&client_order_id_1));
    assert_eq!(canceled1.instrument_id, instrument_eth_usdt.id());
    assert!(ids.contains(&client_order_id_2));
    assert_eq!(canceled2.instrument_id, instrument_eth_usdt.id());
}

#[rstest]
fn test_process_batch_cancel_command(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, Some(cache), None, None);

    // Add SELL limit orderbook delta to have ask initialized
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // Create 2 limits order which will be canceled with batch cancel command
    let client_order_id_1 = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order_1 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id_1)
        .submit(true)
        .build();
    let client_order_id_2 = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut limit_order_2 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1496.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id_2)
        .submit(true)
        .build();

    engine_l2.process_order(&mut limit_order_1, account_id);
    engine_l2.process_order(&mut limit_order_2, account_id);

    let cancel_1 = CancelOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id_1,
        Some(VenueOrderId::from("V1")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    let cancel_2 = CancelOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id_2,
        Some(VenueOrderId::from("V2")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    let batch_cancel_command = BatchCancelOrders::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        vec![cancel_1, cancel_2],
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );

    engine_l2.process_batch_cancel(&batch_cancel_command, account_id);

    // Check we have received 2 OrderAccepted and 2 OrderCanceled events
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 4);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id_1);
    let event2 = saved_messages.get(1).unwrap();
    let accepted = match event2 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in second message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id_2);
    let event3 = saved_messages.get(2).unwrap();
    let canceled1 = match event3 {
        OrderEventAny::Canceled(canceled) => canceled,
        _ => panic!("Expected OrderCanceled event in third message"),
    };
    let event4 = saved_messages.get(3).unwrap();
    let _canceled2 = match event4 {
        OrderEventAny::Canceled(canceled) => canceled,
        _ => panic!("Expected OrderCanceled event in fourth message"),
    };
    assert_eq!(canceled1.client_order_id, client_order_id_1);
}

#[rstest]
fn test_process_cancel_skips_already_canceled_order(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    // The matching core still tracks the order (no cancel has gone through the
    // engine yet) but the cached order is already terminal because an external
    // cancel event was applied. process_cancel must drop the stale command
    // instead of emitting a duplicate OrderCanceled.
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine_l2.process_order(&mut limit_order, account_id);

    let cached_order = cache.borrow().order(&client_order_id).unwrap().clone();
    let canceled_event =
        TestOrderEventStubs::canceled(&cached_order, account_id, Some(VenueOrderId::from("V1")));
    cache
        .borrow_mut()
        .order_mut(&client_order_id)
        .unwrap()
        .apply(canceled_event)
        .unwrap();

    clear_order_event_handler_messages(&order_event_handler);

    let cancel_command = CancelOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id,
        Some(VenueOrderId::from("V1")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    assert!(
        engine_l2.order_exists(client_order_id),
        "matching core should still hold the order before process_cancel runs",
    );

    engine_l2.process_cancel(&cancel_command, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert!(
        saved_messages.is_empty(),
        "expected no events for cancel of already-terminal order, found {saved_messages:?}",
    );
    assert!(
        !engine_l2.order_exists(client_order_id),
        "stale matching-core entry should be purged when the gate fires",
    );
}

#[rstest]
fn test_iterate_purges_already_canceled_order_from_core(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine_l2.process_order(&mut limit_order, account_id);

    let cached_order = cache.borrow().order(&client_order_id).unwrap().clone();
    let canceled_event =
        TestOrderEventStubs::canceled(&cached_order, account_id, Some(VenueOrderId::from("V1")));
    cache
        .borrow_mut()
        .order_mut(&client_order_id)
        .unwrap()
        .apply(canceled_event)
        .unwrap();

    clear_order_event_handler_messages(&order_event_handler);

    assert!(
        engine_l2.order_exists(client_order_id),
        "matching core should still hold the order before iterate runs",
    );

    engine_l2.iterate(UnixNanos::from(1), AggressorSide::NoAggressor);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert!(
        saved_messages.is_empty(),
        "expected no events while purging stale closed order, found {saved_messages:?}",
    );
    assert!(
        !engine_l2.order_exists(client_order_id),
        "stale closed order should be purged during matching iteration",
    );
}

#[rstest]
fn test_process_cancel_all_skips_orders_closed_by_contingent_cascade(
    instrument_eth_usdt: InstrumentAny,
    engine_config: OrderMatchingEngineConfig,
) {
    // Two OUO-linked limit orders. Cancelling the first leg cascades through
    // cancel_contingent_orders, closing the second leg before the loop reaches
    // it. The per-iteration re-fetch must observe that and skip cancelling it
    // a second time.
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        Some(engine_config),
    );

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    let client_order_id_1 = ClientOrderId::from("O-19700101-000000-001-001-1");
    let client_order_id_2 = ClientOrderId::from("O-19700101-000000-001-001-2");

    let mut limit_order_1 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id_1)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![client_order_id_2])
        .submit(true)
        .build();
    let account_id = limit_order_1.account_id().unwrap();

    let mut limit_order_2 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1496.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id_2)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![client_order_id_1])
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_order(limit_order_1.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(limit_order_2.clone(), None, None, false)
        .unwrap();

    engine_l2.process_order(&mut limit_order_1, account_id);
    engine_l2.process_order(&mut limit_order_2, account_id);

    clear_order_event_handler_messages(&order_event_handler);

    let cancel_all_command = CancelAllOrders::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        Some(OrderSide::Buy),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine_l2.process_cancel_all(&cancel_all_command, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let canceled_ids: Vec<_> = saved_messages
        .iter()
        .filter_map(|e| match e {
            OrderEventAny::Canceled(c) => Some(c.client_order_id),
            _ => None,
        })
        .collect();

    assert_eq!(
        canceled_ids.len(),
        2,
        "expected 2 canceled events (one per leg), found {saved_messages:?}",
    );
    assert!(canceled_ids.contains(&client_order_id_1));
    assert!(canceled_ids.contains(&client_order_id_2));
}

#[rstest]
fn test_expire_order(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    // Create order matching engine with gtd support
    let engine_config = OrderMatchingEngineConfig {
        support_gtd_orders: true,
        ..Default::default()
    };
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        None,
        None,
        Some(engine_config),
    );

    // Add SELL limit orderbook delta to have ask initialized
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // Create GTD LIMIT order which will expire after we process tick
    // that has higher timestamp than expire_time.
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let expire_time = "2019-10-23T10:32:49.669Z"
        .parse::<Timestamp>()
        .unwrap()
        .as_nanosecond();
    let tick_time = "2025-10-23T10:32:50.000Z"
        .parse::<Timestamp>()
        .unwrap()
        .as_nanosecond();

    let mut limit_order_expire = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .expire_time(UnixNanos::from(expire_time as u64))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    let tick = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1500.00"),
        Quantity::from("1.000"),
        AggressorSide::Buy,
        TradeId::new("1"),
        UnixNanos::from(tick_time as u64),
        UnixNanos::from(tick_time as u64),
    );
    engine_l2.process_order(&mut limit_order_expire, account_id);
    engine_l2.process_trade_tick(&tick);

    // Check we have received OrderAccepted and then OrderExpired event
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id);
    let event2 = saved_messages.get(1).unwrap();
    let expired = match event2 {
        OrderEventAny::Expired(expired) => expired,
        _ => panic!("Expected OrderExpired event in second message"),
    };
    assert_eq!(expired.client_order_id, client_order_id);
}

#[rstest]
fn test_process_modify_order_rejected_not_found(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    // Create modify order command with client order id that didn't pass through the engine
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let modify_order_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id,
        Some(VenueOrderId::from("V1")),
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine_l2.process_modify(&modify_order_command, account_id);

    // Check if we have received OrderModifyRejected event
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let event = saved_messages.first().unwrap();
    let rejected = match event {
        OrderEventAny::ModifyRejected(rejected) => rejected,
        _ => panic!("Expected OrderRejected event in first message"),
    };

    assert_eq!(rejected.causation_id, Some(modify_order_command.command_id));
    assert_eq!(rejected.client_order_id, client_order_id);
}

// Rejected post-only modify must keep FIFO; the rejected update must not re-key.
#[rstest]
fn test_rejected_post_only_modify_preserves_fifo_priority(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    // Seed ask so the post-only would-cross check has a value
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    let id_first = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_first = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(id_first)
        .post_only(true)
        .submit(true)
        .build();
    engine_l2.process_order(&mut limit_first, account_id);

    let id_second = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut limit_second = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(id_second)
        .post_only(true)
        .submit(true)
        .build();
    engine_l2.process_order(&mut limit_second, account_id);

    // Modify into ask: post_only rejects without dispatching OrderUpdated
    let modify_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        id_first,
        Some(VenueOrderId::from("V1")),
        None,
        Some(Price::from("1500.00")),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine_l2.process_modify(&modify_command, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let rejected_count = saved_messages
        .iter()
        .filter(|e| matches!(e, OrderEventAny::ModifyRejected(_)))
        .count();
    assert_eq!(rejected_count, 1, "post-only modify should be rejected");
    assert!(
        !saved_messages
            .iter()
            .any(|e| matches!(e, OrderEventAny::Updated(_))),
        "rejected modify must not dispatch OrderUpdated, was {saved_messages:?}",
    );

    let bids = engine_l2.get_core().get_orders_bid();
    assert_eq!(bids.len(), 2, "both orders should remain in core");
    assert_eq!(
        bids[0].client_order_id, id_first,
        "first-inserted order must keep FIFO priority after rejected modify",
    );
    assert_eq!(bids[1].client_order_id, id_second);
}

// Rejected modify must not call `snapshot_queue_position`; queue_ahead
// would otherwise reset and erase the queue progress from prior trades.
#[rstest]
fn test_rejected_post_only_modify_preserves_queue_position(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let (mut engine, cache, handler) = get_l1_queue_position_engine(instrument_eth_usdt.clone());

    // BBO bid=100 size=10, ask=101 size=5
    let quote_initial = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("10.000"),
        Quantity::from("5.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote_initial);

    // Pre-add to cache so OrderAccepted applies and the order reaches
    // is_open=true; otherwise process_modify short-circuits before price_changed.
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("100.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .post_only(true)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&handler);

    // Seller aggressor consumes the full visible bid depth: queue_ahead 10 -> 0
    let trade_drain = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Quantity::from("10.000"),
        AggressorSide::Sell,
        TradeId::new("DRAIN"),
        UnixNanos::from(1_u64),
        UnixNanos::from(1_u64),
    );
    engine.process_trade_tick(&trade_drain);
    assert!(
        get_order_event_handler_messages(&handler)
            .iter()
            .all(|e| !matches!(e, OrderEventAny::Filled(_))),
        "drain trade exactly consumes the queue, must not fill the order yet",
    );

    // Replenish bid_size to 10; price unchanged, so queue_ahead stays at zero
    let quote_replenish = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("10.000"),
        Quantity::from("5.000"),
        UnixNanos::from(2_u64),
        UnixNanos::from(2_u64),
    );
    engine.process_quote_tick(&quote_replenish);

    // Post-only modify into ask=101: rejected without OrderUpdated; the
    // price_changed gate must skip snapshot_queue_position
    let modify_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id,
        Some(VenueOrderId::from("V1")),
        None,
        Some(Price::from("101.00")),
        None,
        UUID4::new(),
        UnixNanos::from(3_u64),
        None,
        None, // correlation_id
    );
    engine.process_modify(&modify_command, account_id);
    let after_modify = get_order_event_handler_messages(&handler);
    assert!(
        after_modify
            .iter()
            .any(|e| matches!(e, OrderEventAny::ModifyRejected(_))),
        "post-only modify into ask must be rejected, was {after_modify:?}",
    );
    clear_order_event_handler_messages(&handler);

    // With queue_ahead preserved at zero, this single-unit trade fills.
    // A reset to bid_size=10 would have left it queued.
    let trade_fill = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Quantity::from("1.000"),
        AggressorSide::Sell,
        TradeId::new("FILL"),
        UnixNanos::from(4_u64),
        UnixNanos::from(4_u64),
    );
    engine.process_trade_tick(&trade_fill);

    let messages = get_order_event_handler_messages(&handler);
    let fill = messages
        .iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .unwrap_or_else(|| {
            panic!(
                "queue_ahead must have stayed at zero across the rejected modify; \
             single-unit trade should fill the order, was events {messages:?}",
            )
        });
    assert_eq!(fill.client_order_id, client_order_id);
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
}

// Same shape as the post-only FIFO test for a stop-market trigger
// modified into the market.
#[rstest]
fn test_rejected_stop_market_modify_preserves_fifo_priority(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    // Seed ask so BUY stop trigger checks have a value
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // Two BUY StopMarket at the same trigger above ask: both rest in the
    // stop bucket in insertion order
    let id_first = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut stop_first = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1505.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(id_first)
        .submit(true)
        .build();
    engine_l2.process_order(&mut stop_first, account_id);

    let id_second = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut stop_second = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1505.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(id_second)
        .submit(true)
        .build();
    engine_l2.process_order(&mut stop_second, account_id);

    // Modify trigger to 1495 (below ask 1500, in the market): rejected
    // without dispatching OrderUpdated
    let modify_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        id_first,
        Some(VenueOrderId::from("V1")),
        None,
        None,
        Some(Price::from("1495.00")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine_l2.process_modify(&modify_command, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let rejected_count = saved_messages
        .iter()
        .filter(|e| matches!(e, OrderEventAny::ModifyRejected(_)))
        .count();
    assert_eq!(
        rejected_count, 1,
        "in-market stop modify should be rejected"
    );
    assert!(
        !saved_messages
            .iter()
            .any(|e| matches!(e, OrderEventAny::Updated(_))),
        "rejected stop modify must not dispatch OrderUpdated, was {saved_messages:?}",
    );

    let bids = engine_l2.get_core().get_orders_bid();
    assert_eq!(bids.len(), 2, "both stops should remain in core");
    assert_eq!(
        bids[0].client_order_id, id_first,
        "first-inserted stop must keep FIFO priority after rejected modify",
    );
    assert_eq!(bids[1].client_order_id, id_second);
}

#[rstest]
fn test_update_limit_order_post_only_matched(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    // Add SELL limit orderbook delta to have ask initialized
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // Create BUY LIMIT order post only which will won't be filled
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .post_only(true)
        .submit(true)
        .build();
    engine_l2.process_order(&mut limit_order, account_id);

    // Create ModifyOrder command to update price of the order to be matched
    let modify_order_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id,
        Some(VenueOrderId::from("V1")),
        None,
        Some(Price::from("1500.00")), // Set price which will be matched
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine_l2.process_modify(&modify_order_command, account_id);

    // Check that we have received OrderAccepted and then OrderModifyRejected event because of post only
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id);
    let event2 = saved_messages.get(1).unwrap();
    let rejected = match event2 {
        OrderEventAny::ModifyRejected(rejected) => rejected,
        _ => panic!("Expected OrderModifyRejected event in second message"),
    };
    assert_eq!(rejected.client_order_id, client_order_id);
    assert_eq!(
        rejected.reason,
        Ustr::from(
            "POST_ONLY LIMIT BUY order with new limit px of 1500.00 would have been a TAKER: bid=None, ask=1500.00"
        )
    );
}

#[rstest]
fn test_update_limit_order_valid(instrument_eth_usdt: InstrumentAny, account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    // Add SELL limit orderbook delta to have ask initialized
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // Create BUY LIMIT order post only which will won't be filled
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(limit_order.clone(), None, None, false)
        .unwrap();
    engine_l2.process_order(&mut limit_order, account_id);

    // Create ModifyOrder command to update price to 1500.00 where it will be matched immediately
    let new_limit_price = Price::from("1500.00");
    let modify_order_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id,
        Some(VenueOrderId::from("V1")),
        None,
        Some(new_limit_price),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine_l2.process_modify(&modify_order_command, account_id);

    // Check that we have received OrderAccepted and then OrderUpdated
    // and then OrderFilled as limit order was matched immediately
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 3);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id);
    let event2 = saved_messages.get(1).unwrap();
    let updated = match event2 {
        OrderEventAny::Updated(updated) => updated,
        _ => panic!("Expected OrderUpdated event in second message"),
    };
    assert_eq!(updated.client_order_id, client_order_id);
    assert_eq!(updated.price.unwrap(), new_limit_price);
    let event3 = saved_messages.get(2).unwrap();
    let fill = match event3 {
        OrderEventAny::Filled(fill) => fill,
        _ => panic!("Expected OrderFilled event in third message"),
    };
    assert_eq!(fill.client_order_id, client_order_id);
    assert_eq!(fill.last_px, new_limit_price);
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
}

#[rstest]
#[case::lower("1501")]
#[case::equal("1501.00")]
fn test_update_stop_market_order_valid(
    #[case] trigger_price: &str,
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    // Add SELL limit orderbook delta to have ask initialized
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // Create BUY STOP MARKET order which is not activated as trigger price of 1505.00 is above current ask of 1500.00
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut stop_market_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1505.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut stop_market_order, account_id);

    // Create modify command which moves trigger price to 1501.00 which won't trigger the stop price
    //  as ask is at 1500.00 and order will be correctly updated
    let new_trigger_price = Price::from(trigger_price);
    let modify_order_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id,
        Some(VenueOrderId::from("V1")),
        None,
        None,
        Some(new_trigger_price),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine_l2.process_modify(&modify_order_command, account_id);

    // Check that we have received OrderAccepted and then OrderUpdated
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id);
    let event2 = saved_messages.get(1).unwrap();
    let updated = match event2 {
        OrderEventAny::Updated(updated) => updated,
        _ => panic!("Expected OrderUpdated event in second message"),
    };
    assert_eq!(updated.client_order_id, client_order_id);
    assert_eq!(updated.trigger_price.unwrap(), new_trigger_price);
}

#[rstest]
fn test_update_stop_limit_order_valid_update_not_triggered(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    // Create BUY STOP LIMIT order which is not activated as trigger price of 1505.00 is above current ask of 1500.00
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut stop_market_order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1502.00"))
        .trigger_price(Price::from("1505.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut stop_market_order, account_id);

    // Create modify command which moves trigger price to 1501.00 which won't trigger the stop price again
    // as ask is at 1500.00 and order will be correctly updated
    let new_trigger_price = Price::from("1501.00");
    let modify_order_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id,
        Some(VenueOrderId::from("V1")),
        None,
        None,
        Some(new_trigger_price),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine_l2.process_modify(&modify_order_command, account_id);

    // Check that we have received OrderAccepted and then OrderUpdated
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id);
    let event2 = saved_messages.get(1).unwrap();
    let updated = match event2 {
        OrderEventAny::Updated(updated) => updated,
        _ => panic!("Expected OrderUpdated event in second message"),
    };
    assert_eq!(updated.client_order_id, client_order_id);
    assert_eq!(updated.trigger_price.unwrap(), new_trigger_price);
}

#[rstest]
fn test_process_market_if_touched_order_already_triggered(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    // Add SELL limit orderbook delta to have ask initialized
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // Create MARKET IF TOUCHED order which is already activated as trigger price of 1500.00 is equal to current ask of 1500.00
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut stop_market_order = OrderTestBuilder::new(OrderType::MarketIfTouched)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut stop_market_order, account_id);

    // Check that order was filled immediately with correct price and quantity
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let event = saved_messages.first().unwrap();
    let fill = match event {
        OrderEventAny::Filled(fill) => fill,
        _ => panic!("Expected OrderFilled event in first message"),
    };
    assert_eq!(fill.client_order_id, client_order_id);
    assert_eq!(fill.last_px, Price::from("1500.00"));
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
}

#[rstest]
fn test_update_market_if_touched_order_valid(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    // Create MARKET IF TOUCHED order which is not activated as trigger price of 1505.00 is above current ask of 1500.00
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut stop_market_order = OrderTestBuilder::new(OrderType::MarketIfTouched)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1505.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut stop_market_order, account_id);

    // Create modify command which moves trigger price to 1501.00 which won't trigger the stop price again
    // as ask is at 1500.00 and order will be correctly updated
    let new_trigger_price = Price::from("1501.00");
    let modify_order_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id,
        Some(VenueOrderId::from("V1")),
        None,
        None,
        Some(new_trigger_price),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine_l2.process_modify(&modify_order_command, account_id);

    // Check that we have received OrderAccepted and then OrderUpdated
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id);
    let event2 = saved_messages.get(1).unwrap();
    let updated = match event2 {
        OrderEventAny::Updated(updated) => updated,
        _ => panic!("Expected OrderUpdated event in second message"),
    };
    assert_eq!(updated.client_order_id, client_order_id);
    assert_eq!(updated.trigger_price.unwrap(), new_trigger_price);
}

#[rstest]
fn test_process_limit_if_touched_order_immediate_trigger_and_fill(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    // Add SELL limit orderbook delta to have ask initialized
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // Create LIMIT IF TOUCHED order which is already activated as
    // trigger price of 1500.00 is equal to current ask of 1500.00
    // and limit price of 1505.00 is above current ask of 1500.00
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_if_touched_order = OrderTestBuilder::new(OrderType::LimitIfTouched)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1500.00"))
        .price(Price::from("1505.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut limit_if_touched_order, account_id);

    // Check that order was filled immediately with correct price and quantity
    // We should receive OrderAccepted, OrderTriggered, and OrderFilled event
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 3);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id);
    let event2 = saved_messages.get(1).unwrap();
    let triggered = match event2 {
        OrderEventAny::Triggered(triggered) => triggered,
        _ => panic!("Expected OrderTriggered event in second message"),
    };
    assert_eq!(triggered.client_order_id, client_order_id);
    let event3 = saved_messages.get(2).unwrap();
    let fill = match event3 {
        OrderEventAny::Filled(fill) => fill,
        _ => panic!("Expected OrderFilled event in third message"),
    };
    assert_eq!(fill.client_order_id, client_order_id);
    assert_eq!(fill.last_px, Price::from("1500.00"));
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
}

#[rstest]
fn test_update_limit_if_touched_order_valid(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    // Add SELL limit orderbook delta to have ask initialized
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // Create LIMIT IF TOUCHED order which is not activated as trigger price of 1498.00 is below current ask of 1500.00
    let client_order_id = ClientOrderId::new("O-19700101-000000-001-001-1");
    let mut limit_if_touched_order = OrderTestBuilder::new(OrderType::LimitIfTouched)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1498.00"))
        .price(Price::from("1505.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut limit_if_touched_order, account_id);

    // Create modify command which moves trigger price to 1499.00 which won't trigger the trigger price again
    // as ask is at 1500.00 and order will be correctly updated
    let new_trigger_price = Price::from("1499.00");
    let modify_order_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id,
        Some(VenueOrderId::from("V1")),
        None,
        None,
        Some(new_trigger_price),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine_l2.process_modify(&modify_order_command, account_id);

    // Check that we have received OrderAccepted and then OrderUpdated
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id);
    let event2 = saved_messages.get(1).unwrap();
    let updated = match event2 {
        OrderEventAny::Updated(updated) => updated,
        _ => panic!("Expected OrderUpdated event in second message"),
    };
    assert_eq!(updated.client_order_id, client_order_id);
    assert_eq!(updated.trigger_price.unwrap(), new_trigger_price);
}

#[rstest]
fn test_process_market_to_limit_orders_not_fully_filled(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    // Add SELL limit orderbook delta to have ask initialized
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // Create MARKET TO LIMIT order with quantity of 2 which will be half filled
    // and order half will be accepted as limit order
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut market_to_limit_order = OrderTestBuilder::new(OrderType::MarketToLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2.000"))
        .client_order_id(client_order_id)
        .build();
    // Make order submitted
    let submitted = TestOrderEventStubs::submitted(&market_to_limit_order, account_id);
    market_to_limit_order.apply(submitted).unwrap();
    engine_l2.process_order(&mut market_to_limit_order, account_id);

    // Check sequence of events for MARKET-TO-LIMIT order being not fully filled
    // 1. OrderUpdated - order was updated to new limix price where market order stopped filling
    // 2. OrderFilled - market order which was filled emits filled event
    // 3. OrderAccepted - remaining quantity of market order is accepted as limit order
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 3);
    let event1 = saved_messages.first().unwrap();
    let updated = match event1 {
        OrderEventAny::Updated(order) => order,
        _ => panic!("Expected OrderUpdated event in first message"),
    };
    assert_eq!(updated.client_order_id, client_order_id);
    let event2 = saved_messages.get(1).unwrap();
    let fill = match event2 {
        OrderEventAny::Filled(order) => order,
        _ => panic!("Expected OrderFilled event in second message"),
    };
    assert_eq!(fill.client_order_id, client_order_id);
    let event3 = saved_messages.get(2).unwrap();
    let accepted = match event3 {
        OrderEventAny::Accepted(order) => order,
        _ => panic!("Expected OrderFilled event in third message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id);
    assert_eq!(fill.client_order_id, client_order_id);
    assert_eq!(fill.last_px, Price::from("1500.00"));
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
    // Check that we have one resting limit order in the matching core
    let resting_orders = engine_l2.get_core().get_orders();
    assert_eq!(resting_orders.len(), 1);
    let first_order = resting_orders.first().unwrap();
    assert_eq!(first_order.client_order_id, client_order_id);
}

#[rstest]
fn test_process_trailing_stop_orders_rejeceted_and_valid(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // Create two trailing stop orders
    // 1. TrailingStopMarket BUY order with trigger price of 1498.00 which will be rejected as trigger price is below current ask
    // 2. TrailingStopLimit BUY order with trigger price of 1502.00 which will be accepted as trigger price is above current ask
    let client_order_id_trailing_stop_market = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut trailing_stop_market = OrderTestBuilder::new(OrderType::TrailingStopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1498.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id_trailing_stop_market)
        .trailing_offset(dec!(0.1))
        .limit_offset(dec!(0.1))
        .trailing_offset_type(TrailingOffsetType::Price)
        .submit(true)
        .build();
    let client_order_id_trailing_stop_limit = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut trailing_stop_limit = OrderTestBuilder::new(OrderType::TrailingStopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1502.00"))
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .trailing_offset(dec!(0.1))
        .limit_offset(dec!(0.1))
        .trailing_offset_type(TrailingOffsetType::Price)
        .client_order_id(client_order_id_trailing_stop_limit)
        .submit(true)
        .build();
    engine_l2.process_order(&mut trailing_stop_market, account_id);
    engine_l2.process_order(&mut trailing_stop_limit, account_id);

    // Check that we have received OrderRejected for TrailingStopMarket order
    // and OrderAccepted for TrailingStopLimit order
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);
    let event1 = saved_messages.first().unwrap();
    let rejected = match event1 {
        OrderEventAny::Rejected(rejected) => rejected,
        _ => panic!("Expected OrderRejected event in first message"),
    };
    assert_eq!(
        rejected.client_order_id,
        client_order_id_trailing_stop_market
    );
    let event2 = saved_messages.get(1).unwrap();
    let accepted = match event2 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in second message"),
    };
    assert_eq!(
        accepted.client_order_id,
        client_order_id_trailing_stop_limit
    );
}

fn add_l2_best_bid_ask(
    engine: &mut OrderMatchingEngine,
    instrument_id: InstrumentId,
    bid: Price,
    ask: Price,
) {
    let bid_delta = OrderBookDeltaTestBuilder::new(instrument_id)
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            bid,
            Quantity::from("1.000"),
            1,
        ))
        .build();
    let ask_delta = OrderBookDeltaTestBuilder::new(instrument_id)
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            ask,
            Quantity::from("1.000"),
            2,
        ))
        .build();
    engine.process_order_book_delta(&bid_delta).unwrap();
    engine.process_order_book_delta(&ask_delta).unwrap();
}

fn trailing_stop_is_activated(order: &OrderAny) -> bool {
    match order {
        OrderAny::TrailingStopMarket(inner) => inner.is_activated,
        OrderAny::TrailingStopLimit(inner) => inner.is_activated,
        other => panic!("Expected trailing stop, was {other:?}"),
    }
}

fn build_trailing_stop_for_in_market_policy(
    order_type: OrderType,
    instrument_id: InstrumentId,
    side: OrderSide,
    client_order_id: ClientOrderId,
    activation_price: Option<Price>,
    trigger_price: Option<Price>,
) -> OrderAny {
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id(instrument_id)
        .side(side)
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .trailing_offset(dec!(1))
        .trailing_offset_type(TrailingOffsetType::Price)
        .submit(true);

    if order_type == OrderType::TrailingStopLimit {
        builder.limit_offset(dec!(1));
        builder.price(if side == OrderSide::Buy {
            Price::from("1400.00")
        } else {
            Price::from("1600.00")
        });
    }

    if let Some(price) = activation_price {
        builder.activation_price(price);
    }

    if let Some(price) = trigger_price {
        builder.trigger_price(price);
    }

    builder.build()
}

#[rstest]
fn test_trailing_stop_sell_rejects_activation_already_in_market(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);
    add_l2_best_bid_ask(
        &mut engine_l2,
        instrument_eth_usdt.id(),
        Price::from("1499.00"),
        Price::from("1500.00"),
    );

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut order = build_trailing_stop_for_in_market_policy(
        OrderType::TrailingStopMarket,
        instrument_eth_usdt.id(),
        OrderSide::Sell,
        client_order_id,
        Some(Price::from("1499.00")),
        None,
    );
    engine_l2.process_order(&mut order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);

    let rejected = match saved_messages.first().unwrap() {
        OrderEventAny::Rejected(rejected) => rejected,
        other => panic!("Expected OrderRejected, was {other:?}"),
    };

    assert_eq!(rejected.client_order_id, client_order_id);
    assert_eq!(
        rejected.reason,
        Ustr::from(
            "TRAILING_STOP_MARKET SELL order activation px of 1499.00 was in the market: bid=1499.00, ask=1500.00, but rejected because of configuration"
        )
    );
    assert!(!trailing_stop_is_activated(&order));
}

#[derive(Clone, Copy, Debug)]
enum TrailingStopModify {
    QuantityOnly,
    TriggerOutOfMarket,
    TriggerInMarket,
}

#[derive(Clone, Copy, Debug)]
enum TrailingStopActivation {
    // Activated at market by the first iteration after submit
    Activated,
    // Submitted without an activation price and not yet iterated, so it activates at market
    ActivatesAtMarket,
    // Activation price not yet reached
    Pending,
}

// A trailing stop that is activated, or activates at the current market, rests as a stop, so a
// modify validates its new trigger like a stop (SELL in market when bid <= trigger). While its
// activation price is pending it cannot trigger, so the trigger is not checked, as on submit
#[rstest]
#[case((OrderType::TrailingStopMarket, OrderSide::Sell))]
#[case((OrderType::TrailingStopMarket, OrderSide::Buy))]
#[case((OrderType::TrailingStopLimit, OrderSide::Sell))]
#[case((OrderType::TrailingStopLimit, OrderSide::Buy))]
fn test_modify_trailing_stop_validates_trigger_with_stop_semantics(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    #[case] order: (OrderType, OrderSide),
    #[values(false, true)] reopened: bool,
    #[values(
        TrailingStopActivation::Activated,
        TrailingStopActivation::ActivatesAtMarket,
        TrailingStopActivation::Pending
    )]
    activation: TrailingStopActivation,
    #[values(
        TrailingStopModify::QuantityOnly,
        TrailingStopModify::TriggerOutOfMarket,
        TrailingStopModify::TriggerInMarket
    )]
    modify: TrailingStopModify,
) {
    let (order_type, side) = order;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );
    add_l2_best_bid_ask(
        &mut engine_l2,
        instrument_eth_usdt.id(),
        Price::from("1500.00"),
        Price::from("1501.00"),
    );

    // (pending activation, initial, out of market, in market) for a stop at bid 1500 / ask 1501
    let (pending_activation, initial, out_of_market, in_market) = match side {
        OrderSide::Sell => ("1510.00", "1495.00", "1494.00", "1502.00"),
        _ => ("1490.00", "1507.00", "1508.00", "1499.00"),
    };
    let activation_price = match activation {
        TrailingStopActivation::Pending => Some(Price::from(pending_activation)),
        _ => None,
    };

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut order = build_trailing_stop_for_in_market_policy(
        order_type,
        instrument_eth_usdt.id(),
        side,
        client_order_id,
        activation_price,
        Some(Price::from(initial)),
    );
    engine_l2.process_order(&mut order, account_id);

    let submit_events = get_order_event_handler_messages(&order_event_handler);
    assert!(
        submit_events
            .iter()
            .any(|e| matches!(e, OrderEventAny::Accepted(_))),
        "expected OrderAccepted, was {submit_events:?}",
    );

    // The next iteration activates at market and trails the trigger to bid - 1 / ask + 1
    if !matches!(activation, TrailingStopActivation::ActivatesAtMarket) {
        engine_l2.iterate(UnixNanos::default(), AggressorSide::NoAggressor);
    }
    let resting = cache.borrow().order(&client_order_id).unwrap().clone();
    assert_eq!(
        trailing_stop_is_activated(&resting),
        matches!(activation, TrailingStopActivation::Activated)
    );

    if reopened {
        engine_l2.process_status(MarketStatusAction::Close);
        engine_l2.process_status(MarketStatusAction::Trading);
    }

    clear_order_event_handler_messages(&order_event_handler);

    let (quantity, trigger_price) = match modify {
        TrailingStopModify::QuantityOnly => (Some(Quantity::from("2.000")), None),
        TrailingStopModify::TriggerOutOfMarket => (None, Some(Price::from(out_of_market))),
        TrailingStopModify::TriggerInMarket => (None, Some(Price::from(in_market))),
    };
    let modify_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id,
        None,
        quantity,
        None,
        trigger_price,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine_l2.process_modify(&modify_command, account_id);

    let events = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(events.len(), 1, "expected one event, was {events:?}");
    let checks_trigger = !matches!(activation, TrailingStopActivation::Pending);

    match (modify, &events[0]) {
        (TrailingStopModify::TriggerInMarket, OrderEventAny::ModifyRejected(_))
            if checks_trigger => {}
        (TrailingStopModify::QuantityOnly, OrderEventAny::Updated(updated)) => {
            assert_eq!(updated.quantity, Quantity::from("2.000"));
        }
        (TrailingStopModify::TriggerOutOfMarket, OrderEventAny::Updated(updated)) => {
            assert_eq!(updated.trigger_price, trigger_price);
        }
        (TrailingStopModify::TriggerInMarket, OrderEventAny::Updated(updated))
            if !checks_trigger =>
        {
            assert_eq!(updated.trigger_price, trigger_price);
        }
        (modify, event) => {
            panic!("{modify:?} modify of {activation:?} {side} {order_type}: unexpected {event:?}")
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum OuoSiblingResize {
    TakeProfitPartialFill,
    TakeProfitModify,
}

// A take-profit partial fill (`fill_order`) or quantity modify (`update_contingent_order`) resizes
// its OUO sibling through the modify path, so an activated trailing stop-loss is checked there too
#[rstest]
fn test_ouo_resize_of_activated_trailing_stop_sibling(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    engine_config: OrderMatchingEngineConfig,
    #[values(
        OuoSiblingResize::TakeProfitPartialFill,
        OuoSiblingResize::TakeProfitModify
    )]
    resize: OuoSiblingResize,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        Some(engine_config),
    );
    // Ask above the take-profit so a bid at its price does not cross the book
    add_l2_best_bid_ask(
        &mut engine_l2,
        instrument_eth_usdt.id(),
        Price::from("1500.00"),
        Price::from("1503.00"),
    );

    let stop_loss_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let take_profit_id = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut stop_loss = OrderTestBuilder::new(OrderType::TrailingStopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::from("1495.00"))
        .trailing_offset(dec!(1))
        .trailing_offset_type(TrailingOffsetType::Price)
        .client_order_id(stop_loss_id)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![take_profit_id])
        .submit(true)
        .build();
    let mut take_profit = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .price(Price::from("1502.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(take_profit_id)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![stop_loss_id])
        .submit(true)
        .build();
    // Both legs are cached before either is processed, as the execution engine does
    cache_order(&cache, &stop_loss);
    cache_order(&cache, &take_profit);
    engine_l2.process_order(&mut stop_loss, account_id);
    engine_l2.process_order(&mut take_profit, account_id);
    // Next iteration activates the stop-loss at market and trails it to bid - 1
    engine_l2.iterate(UnixNanos::default(), AggressorSide::NoAggressor);
    assert!(trailing_stop_is_activated(
        &cache.borrow().order(&stop_loss_id).unwrap()
    ));
    clear_order_event_handler_messages(&order_event_handler);

    match resize {
        OuoSiblingResize::TakeProfitPartialFill => {
            // A bid at the take-profit price fills 0.4 of it
            let bid_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
                .book_action(BookAction::Add)
                .book_order(BookOrder::new(
                    OrderSide::Buy,
                    Price::from("1502.00"),
                    Quantity::from("0.400"),
                    3,
                ))
                .build();
            engine_l2.process_order_book_delta(&bid_delta).unwrap();
        }
        OuoSiblingResize::TakeProfitModify => {
            let modify_command = ModifyOrder::new(
                TraderId::test_default(),
                Some(ClientId::from("CLIENT-001")),
                StrategyId::test_default(),
                instrument_eth_usdt.id(),
                take_profit_id,
                None,
                Some(Quantity::from("0.600")),
                None,
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None, // correlation_id
            );
            engine_l2.process_modify(&modify_command, account_id);
        }
    }

    let events = get_order_event_handler_messages(&order_event_handler);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, OrderEventAny::ModifyRejected(_))),
        "{events:?}",
    );
    let cache = cache.borrow();
    assert_eq!(
        cache.order(&take_profit_id).unwrap().leaves_qty(),
        Quantity::from("0.600")
    );
    let stop_loss = cache.order(&stop_loss_id).unwrap();
    assert!(stop_loss.is_open());
    assert_eq!(stop_loss.quantity(), Quantity::from("0.600"));
}

#[derive(Clone, Copy, Debug)]
enum TrailingStopSubmitScenario {
    ActivationMatched,
    TriggerMatched,
    BothMatched,
    NeitherMatched,
    TriggerMatchedBeforeActivation,
}

#[rstest]
#[case((OrderType::TrailingStopMarket, OrderSide::Sell))]
#[case((OrderType::TrailingStopMarket, OrderSide::Buy))]
#[case((OrderType::TrailingStopLimit, OrderSide::Sell))]
#[case((OrderType::TrailingStopLimit, OrderSide::Buy))]
fn test_trailing_stop_in_market_submission_policy(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    #[case] order: (OrderType, OrderSide),
    #[values(false, true)] reopened: bool,
    #[values(true, false)] reject_stop_orders: bool,
    #[values(
        TrailingStopSubmitScenario::ActivationMatched,
        TrailingStopSubmitScenario::TriggerMatched,
        TrailingStopSubmitScenario::BothMatched,
        TrailingStopSubmitScenario::NeitherMatched,
        TrailingStopSubmitScenario::TriggerMatchedBeforeActivation
    )]
    scenario: TrailingStopSubmitScenario,
) {
    let (order_type, side) = order;

    let config = OrderMatchingEngineConfig {
        reject_stop_orders,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));
    add_l2_best_bid_ask(
        &mut engine_l2,
        instrument_eth_usdt.id(),
        Price::from("1499.00"),
        Price::from("1500.00"),
    );

    if reopened {
        engine_l2.process_status(MarketStatusAction::Close);
        engine_l2.process_status(MarketStatusAction::Trading);
    }

    let (activation_in, activation_out, trigger_in, trigger_out) = match side {
        OrderSide::Sell => (
            Price::from("1498.00"),
            Price::from("1510.00"),
            Price::from("1500.00"),
            Price::from("1490.00"),
        ),
        OrderSide::Buy => (
            Price::from("1501.00"),
            Price::from("1490.00"),
            Price::from("1498.00"),
            Price::from("1510.00"),
        ),
    };

    let (activation_price, trigger_price) = match scenario {
        TrailingStopSubmitScenario::ActivationMatched => (Some(activation_in), None),
        TrailingStopSubmitScenario::TriggerMatched => (None, Some(trigger_in)),
        TrailingStopSubmitScenario::BothMatched => (Some(activation_in), Some(trigger_in)),
        TrailingStopSubmitScenario::NeitherMatched => (Some(activation_out), Some(trigger_out)),
        TrailingStopSubmitScenario::TriggerMatchedBeforeActivation => {
            (Some(activation_out), Some(trigger_in))
        }
    };

    let reject_kind = match (scenario, reject_stop_orders) {
        (TrailingStopSubmitScenario::ActivationMatched, true) => Some("activation px"),
        (TrailingStopSubmitScenario::TriggerMatched, _) => Some("trigger px"),
        (TrailingStopSubmitScenario::BothMatched, true) => Some("activation px"),
        (TrailingStopSubmitScenario::BothMatched, false) => Some("trigger px"),
        _ => None,
    };

    let expect_activated = matches!(scenario, TrailingStopSubmitScenario::ActivationMatched)
        && !reject_stop_orders
        && !reopened;

    for (idx, client_order_id) in [
        ClientOrderId::from("O-19700101-000000-001-001-1"),
        ClientOrderId::from("O-19700101-000000-001-001-2"),
    ]
    .into_iter()
    .enumerate()
    {
        clear_order_event_handler_messages(&order_event_handler);
        let mut order = build_trailing_stop_for_in_market_policy(
            order_type,
            instrument_eth_usdt.id(),
            side,
            client_order_id,
            activation_price,
            trigger_price,
        );
        engine_l2.process_order(&mut order, account_id);

        let saved_messages = get_order_event_handler_messages(&order_event_handler);

        if let Some(kind) = reject_kind {
            let px = if kind == "activation px" {
                activation_price.unwrap()
            } else {
                trigger_price.unwrap()
            };

            assert_eq!(saved_messages.len(), 1, "replay {idx}");

            let rejected = match saved_messages.first().unwrap() {
                OrderEventAny::Rejected(rejected) => rejected,
                other => panic!("Expected OrderRejected on replay {idx}, was {other:?}"),
            };

            assert_eq!(rejected.client_order_id, client_order_id);
            assert_eq!(
                rejected.reason,
                Ustr::from(&format!(
                    "{order_type} {side} order {kind} of {px} was in the market: bid=1499.00, ask=1500.00, but rejected because of configuration"
                ))
            );
            assert!(!trailing_stop_is_activated(&order));
        } else {
            let accepted = match saved_messages.first().unwrap() {
                OrderEventAny::Accepted(accepted) => accepted,
                other => panic!("Expected OrderAccepted on replay {idx}, was {other:?}"),
            };

            assert_eq!(accepted.client_order_id, client_order_id);
            assert_eq!(trailing_stop_is_activated(&order), expect_activated);

            if expect_activated && trigger_price.is_none() {
                assert_eq!(saved_messages.len(), 2, "replay {idx}");

                let updated = match saved_messages.get(1).unwrap() {
                    OrderEventAny::Updated(updated) => updated,
                    other => panic!("Expected OrderUpdated on replay {idx}, was {other:?}"),
                };

                assert_eq!(updated.client_order_id, client_order_id);
                assert!(updated.trigger_price.is_some());
            } else {
                assert_eq!(saved_messages.len(), 1, "replay {idx}");
            }
        }
    }
}

#[rstest]
fn test_updating_of_trailing_stop_market_order_with_no_trigger_price_set(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // Create TrailingStopMarket BUY order which is not triggered
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut trailing_stop_market = OrderTestBuilder::new(OrderType::TrailingStopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .trigger_price(Price::from("1505.00"))
        // Explicitly use LAST_PRICE here because this test drives the trailing update via TradeTicks.
        // TriggerType::Default is documented to behave like BID_ASK (quote-based) and will not update
        // from last-trade-only data.
        .trigger_type(TriggerType::LastPrice)
        .trailing_offset(dec!(1))
        .limit_offset(dec!(1))
        .trailing_offset_type(TrailingOffsetType::Price)
        .submit(true)
        .build();
    engine_l2.process_order(&mut trailing_stop_market, account_id);

    // Move the market down to 1480.00 so that Trailing buy order is recalculated
    let tick = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1480.00"),
        Quantity::from("1.000"),
        AggressorSide::Sell,
        TradeId::from("1"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine_l2.process_trade_tick(&tick);

    // Check that we have received OrderAccepted and then OrderUpdated
    // with new trigger price of 1481.00 because of trailing offset of 1
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id);
    let event2 = saved_messages.get(1).unwrap();
    let updated = match event2 {
        OrderEventAny::Updated(updated) => updated,
        _ => panic!("Expected OrderUpdated event in second message"),
    };
    assert_eq!(updated.client_order_id, client_order_id);
    assert_eq!(updated.trigger_price.unwrap(), Price::from("1481.00"));
}

#[rstest]
fn test_trailing_stop_market_activates_at_market_and_materializes_trigger(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // TrailingStopMarket with neither trigger_price nor activation_price: it activates at
    // market and its trigger materializes from `trailing_offset` on the first update.
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut trailing_stop_market = OrderTestBuilder::new(OrderType::TrailingStopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .trigger_type(TriggerType::LastPrice)
        .trailing_offset(dec!(1))
        .trailing_offset_type(TrailingOffsetType::Price)
        .submit(true)
        .build();

    assert_eq!(trailing_stop_market.trigger_price(), None);
    assert_eq!(trailing_stop_market.activation_price(), None);

    engine_l2.process_order(&mut trailing_stop_market, account_id);

    let tick = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1480.00"),
        Quantity::from("1.000"),
        AggressorSide::Sell,
        TradeId::from("1"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine_l2.process_trade_tick(&tick);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);
    let accepted = match saved_messages.first().unwrap() {
        OrderEventAny::Accepted(accepted) => accepted,
        other => panic!("Expected OrderAccepted, was {other:?}"),
    };
    assert_eq!(accepted.client_order_id, client_order_id);
    let updated = match saved_messages.get(1).unwrap() {
        OrderEventAny::Updated(updated) => updated,
        other => panic!("Expected OrderUpdated, was {other:?}"),
    };
    assert_eq!(updated.client_order_id, client_order_id);
    // Trigger materializes at last (1480) + trailing_offset (1) for a BUY
    assert_eq!(updated.trigger_price.unwrap(), Price::from("1481.00"));
}

#[rstest]
fn test_trailing_stop_limit_activates_at_market_and_materializes_prices(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // TrailingStopLimit with neither trigger_price nor limit price nor activation_price: both
    // trigger and limit materialize from the offsets on the first update after activation.
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut trailing_stop_limit = OrderTestBuilder::new(OrderType::TrailingStopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .trigger_type(TriggerType::LastPrice)
        .trailing_offset(dec!(1))
        .limit_offset(dec!(2))
        .trailing_offset_type(TrailingOffsetType::Price)
        .submit(true)
        .build();

    assert_eq!(trailing_stop_limit.trigger_price(), None);
    assert_eq!(trailing_stop_limit.price(), None);
    assert_eq!(trailing_stop_limit.activation_price(), None);

    engine_l2.process_order(&mut trailing_stop_limit, account_id);

    let tick = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1480.00"),
        Quantity::from("1.000"),
        AggressorSide::Sell,
        TradeId::from("1"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine_l2.process_trade_tick(&tick);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);

    let accepted = match saved_messages.first().unwrap() {
        OrderEventAny::Accepted(accepted) => accepted,
        other => panic!("Expected OrderAccepted, was {other:?}"),
    };

    assert_eq!(accepted.client_order_id, client_order_id);

    let updated = match saved_messages.get(1).unwrap() {
        OrderEventAny::Updated(updated) => updated,
        other => panic!("Expected OrderUpdated, was {other:?}"),
    };

    assert_eq!(updated.client_order_id, client_order_id);
    // Trigger materializes at last (1480) + trailing_offset (1); limit at last + limit_offset (2)
    assert_eq!(updated.trigger_price.unwrap(), Price::from("1481.00"));
    assert_eq!(updated.price.unwrap(), Price::from("1482.00"));
}

#[rstest]
fn test_trailing_stop_activation_does_not_rewrite_order_events(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let (database, control) = FailNthAddOrderDatabase::create();
    let cache = Rc::new(RefCell::new(Cache::new(None, Some(Box::new(database)))));
    let _order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );
    // Deferred dispatch queues events for the execution engine, as the sandbox does
    let pending = Rc::new(RefCell::new(Vec::new()));

    if deferred {
        let pending = pending.clone();
        engine.set_event_handler(Rc::new(move |event| pending.borrow_mut().push(event)));
    }

    engine.process_quote_tick(&QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1500.00"),
        Price::from("1501.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    ));
    let mut order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .trailing_offset(dec!(10))
        .trailing_offset_type(TrailingOffsetType::Price)
        .submit(true)
        .build();

    engine.process_order(&mut order, account_id);

    let queued: Vec<OrderEventAny> = pending.borrow_mut().drain(..).collect();
    for event in &queued {
        cache.borrow_mut().update_order(event).unwrap();
    }

    let (status, is_activated) = match &*cache.borrow().order(&order.client_order_id()).unwrap() {
        OrderAny::TrailingStopMarket(order) => (order.status(), order.is_activated),
        other => panic!("Expected trailing stop market order, was {other:?}"),
    };

    let events = control.order_events();
    let has_duplicates = events
        .iter()
        .enumerate()
        .any(|(i, event)| events[..i].contains(event));
    let accepted_count = events
        .iter()
        .filter(|event| event.event_type() == OrderEventType::Accepted)
        .count();
    let replayed = OrderAny::from_events(
        std::iter::once(OrderEventAny::Initialized(order.init_event().clone()))
            .chain(events.iter().cloned())
            .collect(),
    )
    .unwrap();
    assert_eq!(status, OrderStatus::Accepted);
    assert!(is_activated);
    assert!(!has_duplicates, "duplicate events {events:?}");
    assert_eq!(accepted_count, 1, "persisted events {events:?}");
    assert_eq!(replayed.status(), OrderStatus::Accepted);
}

#[rstest]
fn test_basis_point_trailing_stop_fills_at_trigger_on_bar_through_it(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let instrument = crypto_perpetual_with_price_precision(instrument_eth_usdt, 2, "0.25");
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine =
        get_order_matching_engine(instrument.clone(), None, Some(cache.clone()), None, None);
    engine.process_quote_tick(&QuoteTick::new(
        instrument.id(),
        Price::from("1500.00"),
        Price::from("1500.25"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    ));
    let mut order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .trigger_type(TriggerType::Default)
        .trailing_offset(dec!(33))
        .trailing_offset_type(TrailingOffsetType::BasisPoints)
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);

    // A 33 bps trail from the 1500.00 bid is 1495.05, between two 0.25 increments
    let trailed_trigger = cache
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .trigger_price();

    engine.process_bar(&Bar::new(
        BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL"),
        Price::from("1500.00"),
        Price::from("1500.00"),
        Price::from("1490.00"),
        Price::from("1491.00"),
        Quantity::from("4.000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    ));

    let fill_prices: Vec<Price> = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill.last_px),
            _ => None,
        })
        .collect();
    assert_eq!(trailed_trigger, Some(Price::from("1495.00")));
    assert_eq!(fill_prices, vec![Price::from("1495.00")]);
    assert_eq!(
        cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .status(),
        OrderStatus::Filled
    );
}

#[rstest]
fn test_trailing_stop_limit_with_price_does_not_fill_before_trigger(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );
    let bid_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("1500.00"),
            Quantity::from("10.000"),
            1,
        ))
        .build();
    let ask_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1501.00"),
            Quantity::from("10.000"),
            2,
        ))
        .build();
    engine.process_order_book_delta(&bid_delta).unwrap();
    engine.process_order_book_delta(&ask_delta).unwrap();

    // The limit price sits below the bid, so a plain limit would fill at once
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut order = OrderTestBuilder::new(OrderType::TrailingStopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .price(Price::from("1490.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .trailing_offset(dec!(1))
        .limit_offset(dec!(10))
        .trailing_offset_type(TrailingOffsetType::Price)
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    engine.process_order_book_delta(&bid_delta).unwrap();

    let fills = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .filter(|event| event.event_type() == OrderEventType::Filled)
        .count();
    assert_eq!(fills, 0);
    let resting = engine.get_core().get_order(client_order_id).unwrap();
    assert_eq!(resting.trigger_price, Some(Price::from("1499.00")));
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Accepted
    );
}

#[rstest]
#[case::partial_fill(false, "0.400")]
#[case::modify(true, "0.000")]
fn test_ouo_quote_stop_resize_uses_base_quantity(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] modify: bool,
    #[case] take_profit_filled: &str,
    #[values(false, true)] deferred: bool,
    #[values("1600.000", "0.600")] stop_qty: &str,
) {
    let instrument = instrument_eth_usdt;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let _handler = order_event_handler_with_cache(cache.clone());
    let mut engine =
        get_order_matching_engine_l2(instrument.clone(), None, Some(cache.clone()), None, None);
    let events = Rc::new(RefCell::new(Vec::new()));
    let recorded = events.clone();
    let handler_cache = cache.clone();
    engine.set_event_handler(Rc::new(move |event| {
        if !deferred {
            handler_cache.borrow_mut().update_order(&event).unwrap();
        }

        recorded.borrow_mut().push(event);
    }));

    let add_level = |side, price: &str, size: &str, id| {
        OrderBookDeltaTestBuilder::new(instrument.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                side,
                Price::from(price),
                Quantity::from(size),
                id,
            ))
            .build()
    };

    engine
        .process_order_book_delta(&add_level(OrderSide::Buy, "1500.00", "10.000", 1))
        .unwrap();
    engine
        .process_order_book_delta(&add_level(OrderSide::Sell, "1700.00", "10.000", 2))
        .unwrap();
    let tp_id = ClientOrderId::from("QUOTE-TP");
    let sl_id = ClientOrderId::from("QUOTE-SL");
    let mut tp = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(tp_id)
        .side(OrderSide::Sell)
        .price(Price::from("1600.00"))
        .quantity(Quantity::from("1600.000"))
        .quote_quantity(true)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![sl_id])
        .reduce_only(false)
        .submit(true)
        .build();
    let mut sl = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(sl_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("1400.00"))
        .quantity(Quantity::from(stop_qty))
        .quote_quantity(true)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![tp_id])
        .reduce_only(false)
        .submit(true)
        .build();
    cache_order(&cache, &sl);
    engine.process_order(&mut tp, account_id);
    engine.process_order(&mut sl, account_id);

    if deferred {
        for event in events.borrow_mut().drain(..) {
            cache.borrow_mut().update_order(&event).unwrap();
        }
    } else {
        events.borrow_mut().clear();
    }

    if modify {
        let command = ModifyOrder::new(
            TraderId::test_default(),
            None,
            StrategyId::test_default(),
            instrument.id(),
            tp_id,
            None,
            Some(Quantity::from("0.600")),
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );
        engine.process_modify(&command, account_id);
    } else {
        engine
            .process_order_book_delta(&add_level(OrderSide::Buy, "1600.00", "0.400", 3))
            .unwrap();
    }

    let updates: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Updated(update) if update.client_order_id == sl_id => Some(*update),
            _ => None,
        })
        .collect();

    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].quantity, Quantity::from("0.600"));
    assert_eq!(updates[0].price, None);
    assert_eq!(updates[0].trigger_price, Some(Price::from("1400.00")));
    assert!(!updates[0].is_quote_quantity);

    if deferred {
        let stop = cache.borrow().order(&sl_id).unwrap().clone();
        assert_eq!(stop.quantity(), Quantity::from(stop_qty));
        assert!(stop.is_quote_quantity());
    }

    engine
        .process_order_book_delta(&OrderBookDelta::clear(
            instrument.id(),
            0,
            0.into(),
            0.into(),
        ))
        .unwrap();
    engine
        .process_order_book_delta(&add_level(OrderSide::Buy, "1390.00", "10.000", 4))
        .unwrap();

    if deferred {
        for event in events.borrow_mut().drain(..) {
            cache.borrow_mut().update_order(&event).unwrap();
        }
    }

    let stop = cache.borrow().order(&sl_id).unwrap().clone();
    assert_eq!(
        cache.borrow().order(&tp_id).unwrap().filled_qty(),
        Quantity::from(take_profit_filled)
    );
    assert_eq!(stop.status(), OrderStatus::Filled);
    assert_eq!(stop.quantity(), Quantity::from("0.600"));
    assert_eq!(stop.filled_qty(), Quantity::from("0.600"));
    assert!(!stop.is_quote_quantity());
}

#[rstest]
#[case::linear_base_local(false, false, false, false)]
#[case::linear_quote_local(true, false, false, true)]
#[case::inverse_base_local(false, true, false, true)]
#[case::inverse_quote_local(true, true, false, true)]
#[case::linear_base_inverse(false, false, true, true)]
#[case::linear_quote_inverse(true, false, true, true)]
#[case::inverse_base_linear(false, true, true, false)]
#[case::inverse_quote_linear(true, true, true, false)]
fn test_ouo_quote_stop_modify_preserves_quantity_units(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
    #[case] source_quote: bool,
    #[case] inverse: bool,
    #[case] other_instrument: bool,
    #[case] sibling_quote: bool,
) {
    let inverse_instrument = btcusd_inverse_perp(1, 0, Price::from("0.5"), Quantity::from("1"));
    let inverse_instrument = InstrumentAny::CryptoPerpetual(inverse_instrument);
    let instrument = if inverse {
        inverse_instrument.clone()
    } else {
        instrument_eth_usdt.clone()
    };

    let sibling_instrument = if !other_instrument {
        instrument.clone()
    } else if inverse {
        instrument_eth_usdt
    } else {
        inverse_instrument
    };

    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    cache
        .borrow_mut()
        .add_instrument(sibling_instrument.clone())
        .unwrap();
    let _handler = order_event_handler_with_cache(cache.clone());
    let mut engine =
        get_order_matching_engine(instrument.clone(), None, Some(cache.clone()), None, None);
    engine.process_quote_tick(&QuoteTick::new(
        instrument.id(),
        Price::from("1500.0"),
        Price::from("1501.0"),
        Quantity::from("1000"),
        Quantity::from("1000"),
        UnixNanos::default(),
        UnixNanos::default(),
    ));
    let source_id = ClientOrderId::from("MODIFY-SOURCE");
    let sibling_id = ClientOrderId::from("MODIFY-SIBLING");

    let mut orders = Vec::new();

    for (id, peer, quote, trigger, instrument_id) in [
        (
            source_id,
            sibling_id,
            source_quote,
            "1400.0",
            instrument.id(),
        ),
        (
            sibling_id,
            source_id,
            true,
            "1300.0",
            sibling_instrument.id(),
        ),
    ] {
        let order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(instrument_id)
            .client_order_id(id)
            .side(OrderSide::Sell)
            .trigger_price(Price::from(trigger))
            .quantity(Quantity::from("100"))
            .quote_quantity(quote)
            .contingency_type(ContingencyType::Ouo)
            .linked_order_ids(vec![peer])
            .reduce_only(false)
            .submit(true)
            .build();
        cache_order(&cache, &order);
        orders.push(order);
    }

    engine.process_order(&mut orders[0], account_id);

    if other_instrument {
        let mut sibling_engine =
            get_order_matching_engine(sibling_instrument, None, Some(cache.clone()), None, None);
        sibling_engine.process_order(&mut orders[1], account_id);
    } else {
        engine.process_order(&mut orders[1], account_id);
    }

    let pending = Rc::new(RefCell::new(Vec::new()));
    if deferred {
        let pending = pending.clone();
        engine.set_event_handler(Rc::new(move |event| pending.borrow_mut().push(event)));
    }

    let command = ModifyOrder::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        instrument.id(),
        source_id,
        None,
        Some(Quantity::from("60")),
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    engine.process_modify(&command, account_id);

    for event in pending.borrow_mut().drain(..) {
        cache.borrow_mut().update_order(&event).unwrap();
    }

    let source = cache.borrow().order(&source_id).unwrap().clone();
    let sibling = cache.borrow().order(&sibling_id).unwrap().clone();
    assert_eq!(source.status(), OrderStatus::Accepted);
    assert_eq!(source.quantity(), Quantity::from("60"));
    assert_eq!(source.is_quote_quantity(), source_quote);
    assert_eq!(source.trigger_price(), Some(Price::from("1400.0")));
    assert_eq!(sibling.status(), OrderStatus::Accepted);
    assert_eq!(sibling.quantity(), Quantity::from("60"));
    assert_eq!(sibling.is_quote_quantity(), sibling_quote);
    assert_eq!(sibling.trigger_price(), Some(Price::from("1300.0")));
}

#[rstest]
fn test_ouo_partial_fill_resizes_sibling_with_off_tick_trailing_trigger(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    engine_config: OrderMatchingEngineConfig,
) {
    let instrument = crypto_perpetual_with_price_precision(instrument_eth_usdt, 2, "0.25");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine_l2(
        instrument.clone(),
        None,
        Some(cache.clone()),
        None,
        Some(engine_config),
    );

    let add_level = |side: OrderSide, price: &str, size: &str, order_id: u64| {
        OrderBookDeltaTestBuilder::new(instrument.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                side,
                Price::from(price),
                Quantity::from(size),
                order_id,
            ))
            .build()
    };

    engine
        .process_order_book_delta(&add_level(OrderSide::Buy, "1500.25", "10.000", 1))
        .unwrap();
    engine
        .process_order_book_delta(&add_level(OrderSide::Sell, "1700.00", "10.000", 2))
        .unwrap();
    let take_profit_id = ClientOrderId::from("O-TP");
    let stop_loss_id = ClientOrderId::from("O-SL");
    let mut take_profit = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(take_profit_id)
        .side(OrderSide::Sell)
        .price(Price::from("1600.00"))
        .quantity(Quantity::from("1.000"))
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![stop_loss_id])
        .submit(true)
        .build();
    let mut stop_loss = OrderTestBuilder::new(OrderType::TrailingStopMarket)
        .instrument_id(instrument.id())
        .client_order_id(stop_loss_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .trailing_offset(dec!(7))
        .trailing_offset_type(TrailingOffsetType::BasisPoints)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![take_profit_id])
        .submit(true)
        .build();
    cache_order(&cache, &stop_loss);
    engine.process_order(&mut take_profit, account_id);
    engine.process_order(&mut stop_loss, account_id);

    // A 7 bps trail from the 1500.25 bid is about 1499.20, which rounds to 1499.25
    let trailed_trigger = cache.borrow().order(&stop_loss_id).unwrap().trigger_price();

    // A bid at the take-profit price fills 0.4 of it, which resizes the stop loss
    engine
        .process_order_book_delta(&add_level(OrderSide::Buy, "1600.00", "0.400", 3))
        .unwrap();

    let modify_rejections = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .filter(|event| event.event_type() == OrderEventType::ModifyRejected)
        .count();
    assert_eq!(trailed_trigger, Some(Price::from("1499.25")));
    assert_eq!(modify_rejections, 0);
    assert_eq!(
        cache.borrow().order(&take_profit_id).unwrap().filled_qty(),
        Quantity::from("0.400")
    );
    assert_eq!(
        cache.borrow().order(&stop_loss_id).unwrap().quantity(),
        Quantity::from("0.600")
    );
}

#[rstest]
fn test_ouo_partial_fill_resizes_restored_sibling_with_off_increment_trigger(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    engine_config: OrderMatchingEngineConfig,
) {
    let instrument = crypto_perpetual_with_price_precision(instrument_eth_usdt, 2, "0.25");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine_l2(
        instrument.clone(),
        None,
        Some(cache.clone()),
        None,
        Some(engine_config),
    );

    let add_level = |side: OrderSide, price: &str, size: &str, order_id: u64| {
        OrderBookDeltaTestBuilder::new(instrument.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                side,
                Price::from(price),
                Quantity::from(size),
                order_id,
            ))
            .build()
    };

    engine
        .process_order_book_delta(&add_level(OrderSide::Buy, "1500.25", "10.000", 1))
        .unwrap();
    engine
        .process_order_book_delta(&add_level(OrderSide::Sell, "1700.00", "10.000", 2))
        .unwrap();
    let take_profit_id = ClientOrderId::from("O-TP");
    let stop_loss_id = ClientOrderId::from("O-SL");
    let mut take_profit = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(take_profit_id)
        .side(OrderSide::Sell)
        .price(Price::from("1600.00"))
        .quantity(Quantity::from("1.000"))
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![stop_loss_id])
        .submit(true)
        .build();

    let mut stop_loss = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(stop_loss_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("1499.20"))
        .quantity(Quantity::from("1.000"))
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![take_profit_id])
        .submit(true)
        .build();

    // Both were accepted before a restart, the stop loss with a trigger off the 0.25 increment
    for (order, venue_order_id) in [(&mut take_profit, "V-TP"), (&mut stop_loss, "V-SL")] {
        let accepted =
            TestOrderEventStubs::accepted(order, account_id, VenueOrderId::from(venue_order_id));
        order.apply(accepted).unwrap();
        cache_order(&cache, order);
        engine.restore_open_order(order, account_id);
    }

    // A bid at the take-profit price fills 0.4 of it, which resizes the stop loss
    engine
        .process_order_book_delta(&add_level(OrderSide::Buy, "1600.00", "0.400", 3))
        .unwrap();

    let modify_rejections = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .filter(|event| event.event_type() == OrderEventType::ModifyRejected)
        .count();
    assert_eq!(modify_rejections, 0);
    assert_eq!(
        cache.borrow().order(&take_profit_id).unwrap().filled_qty(),
        Quantity::from("0.400")
    );
    assert_eq!(
        cache.borrow().order(&stop_loss_id).unwrap().quantity(),
        Quantity::from("0.600")
    );
    assert_eq!(
        cache.borrow().order(&stop_loss_id).unwrap().trigger_price(),
        Some(Price::from("1499.20"))
    );
}

#[rstest]
#[case(ContingencyType::Oco)]
#[case(ContingencyType::Ouo)]
fn test_updating_of_contingent_orders(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
    #[case] contingency_type: ContingencyType,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let engine_config = OrderMatchingEngineConfig {
        support_contingent_orders: true,
        ..Default::default()
    };
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        Some(engine_config),
    );

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    let client_order_id_primary = ClientOrderId::from("O-19700101-000000-001-001-1");
    let client_order_id_contingent = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut primary_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1495.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id_primary)
        .contingency_type(contingency_type)
        .linked_order_ids(vec![client_order_id_contingent])
        .submit(true)
        .build();
    let mut contingent_stop_market_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id_contingent)
        .linked_order_ids(vec![client_order_id_primary])
        .contingency_type(contingency_type)
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_order(primary_order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(contingent_stop_market_order.clone(), None, None, false)
        .unwrap();
    engine_l2.process_order(&mut primary_order, account_id);

    engine_l2.process_order(&mut contingent_stop_market_order, account_id);

    let modify_order_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id_primary,
        Some(VenueOrderId::from("V1")),
        Some(Quantity::from("2.000")),
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    let pending = Rc::new(RefCell::new(Vec::new()));
    if deferred {
        let events = pending.clone();
        engine_l2.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
    }
    engine_l2.process_modify(&modify_order_command, account_id);

    for event in pending.borrow_mut().drain(..) {
        msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), event);
    }

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 4);
    let event1 = saved_messages.first().unwrap();
    let accepted = match event1 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in first message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id_primary);
    let event2 = saved_messages.get(1).unwrap();
    let accepted = match event2 {
        OrderEventAny::Accepted(accepted) => accepted,
        _ => panic!("Expected OrderAccepted event in second message"),
    };
    assert_eq!(accepted.client_order_id, client_order_id_contingent);
    let event3 = saved_messages.get(2).unwrap();
    let updated = match event3 {
        OrderEventAny::Updated(updated) => updated,
        _ => panic!("Expected OrderUpdated event in third message"),
    };
    assert_eq!(updated.client_order_id, client_order_id_primary);
    assert_eq!(updated.quantity, Quantity::from("2.000"));
    let event4 = saved_messages.get(3).unwrap();
    let updated = match event4 {
        OrderEventAny::Updated(updated) => updated,
        _ => panic!("Expected OrderUpdated event in fourth message"),
    };
    assert_eq!(updated.client_order_id, client_order_id_contingent);
    assert_eq!(updated.quantity, Quantity::from("2.000"));
}

#[rstest]
#[case::lower("80")]
#[case::equal("80.000")]
fn test_reduce_only_order_exceeding_position_quantity(
    #[case] quantity: &str,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );
    let opening = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("79.500"))
        .client_order_id(ClientOrderId::from("REDUCE-OPEN"))
        .submit(true)
        .build();
    let position_id = PositionId::new(format!(
        "{}-{}",
        instrument_eth_usdt.id(),
        opening.strategy_id()
    ));
    let opening_fill = build_order_filled(
        opening.trader_id(),
        opening.strategy_id(),
        opening.instrument_id(),
        opening.client_order_id(),
        VenueOrderId::from("REDUCE-OPEN-VENUE"),
        account_id,
        TradeId::from("REDUCE-OPEN-TRADE"),
        OrderSide::Buy,
        OrderType::Market,
        opening.quantity(),
        Price::from("1490.00"),
        instrument_eth_usdt.quote_currency(),
        LiquiditySide::Taker,
        Some(position_id),
        Some(Money::zero(instrument_eth_usdt.quote_currency())),
    );
    let mut position = Position::new(&instrument_eth_usdt, opening_fill);
    cache
        .borrow_mut()
        .add_order(opening, Some(position_id), None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    engine
        .process_order_book_delta(
            &OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
                .book_action(BookAction::Add)
                .book_order(BookOrder::new(
                    OrderSide::Buy,
                    Price::from("1500.00"),
                    Quantity::from("100.000"),
                    1,
                ))
                .build(),
        )
        .unwrap();
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from(quantity))
        .price(Price::from("1500.00"))
        .reduce_only(true)
        .submit(true)
        .build();

    engine.process_order(&mut order, account_id);
    engine.iterate(UnixNanos::from(1), AggressorSide::NoAggressor);

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(events.len(), 3);
    let OrderEventAny::Accepted(accepted) = &events[0] else {
        panic!("Expected acceptance")
    };
    let OrderEventAny::Updated(updated) = &events[1] else {
        panic!("Expected reduce-only cap")
    };
    let OrderEventAny::Filled(fill) = &events[2] else {
        panic!("Expected closing fill")
    };
    assert_eq!(accepted.client_order_id, order.client_order_id());
    assert_eq!(updated.client_order_id, order.client_order_id());
    assert_eq!(updated.quantity.as_decimal(), dec!(79.500));
    assert_eq!(fill.client_order_id, order.client_order_id());
    assert_eq!(fill.order_side, OrderSide::Sell);
    assert_eq!(fill.last_px, Price::from("1500.00"));
    assert_eq!(fill.last_qty, Quantity::from("79.500"));
    position.apply(fill);
    assert!(position.is_closed());
    assert_eq!(position.quantity, Quantity::from("0.000"));
    let cache = cache.borrow();
    let cached = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(cached.quantity(), Quantity::from("79.500"));
    assert_eq!(cached.filled_qty().as_decimal(), dec!(79.500));
    assert_eq!(cached.leaves_qty(), Quantity::from("0.000"));
    assert_eq!(cached.status(), OrderStatus::Filled);
    assert!(!engine.order_exists(order.client_order_id()));
}

#[rstest]
#[case::market(OrderType::Market, None, "HEDGE-RO-MARKET")]
#[case::limit(OrderType::Limit, Some(Price::from("1000.00")), "HEDGE-RO-LIMIT")]
fn test_hedging_reduce_only_order_without_cached_position_id_uses_open_position(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] order_type: OrderType,
    #[case] price: Option<Price>,
    #[case] client_order_id: &str,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    cache
        .borrow_mut()
        .add_instrument(instrument_eth_usdt.clone())
        .unwrap();

    let engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Hedging,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let mut engine = CachingEngine {
        engine,
        cache: cache.clone(),
    };

    let position_id = PositionId::from("P-HEDGE-OPEN");
    let opening_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("HEDGE-OPEN"))
        .build();
    let opening_fill = build_order_filled(
        opening_order.trader_id(),
        opening_order.strategy_id(),
        opening_order.instrument_id(),
        opening_order.client_order_id(),
        VenueOrderId::from("V-HEDGE-OPEN"),
        account_id,
        TradeId::new("T-HEDGE-OPEN"),
        opening_order.order_side(),
        opening_order.order_type(),
        opening_order.quantity(),
        Price::from("1000.00"),
        instrument_eth_usdt.quote_currency(),
        LiquiditySide::Taker,
        Some(position_id),
        None,
    );
    let position = Position::new(&instrument_eth_usdt, opening_fill);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let bid = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("1000.00"),
            Quantity::from("2.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&bid).unwrap();

    let client_order_id = ClientOrderId::from(client_order_id);
    let mut order_builder = OrderTestBuilder::new(order_type);
    order_builder
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .reduce_only(true)
        .submit(true);

    if let Some(price) = price {
        order_builder.price(price);
    }

    let mut close_order = order_builder.build();
    engine.process_order(&mut close_order, account_id);

    let messages = get_order_event_handler_messages(&order_event_handler);
    let fill = messages
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id == client_order_id => Some(fill),
            _ => None,
        })
        .expect("Expected reduce-only order to fill");

    assert_eq!(fill.position_id, Some(position_id));
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
    assert!(!messages.iter().any(|event| {
        matches!(
            event,
            OrderEventAny::Rejected(rejected) if rejected.client_order_id == client_order_id
        )
    }));
    assert!(!messages.iter().any(|event| {
        matches!(
            event,
            OrderEventAny::Canceled(canceled) if canceled.client_order_id == client_order_id
        )
    }));
}

#[rstest]
fn test_hedging_reduce_only_fallback_scopes_open_position_to_order_strategy(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    cache
        .borrow_mut()
        .add_instrument(instrument_eth_usdt.clone())
        .unwrap();

    let engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Hedging,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let mut engine = CachingEngine {
        engine,
        cache: cache.clone(),
    };

    let strategy_a = StrategyId::from("S-HEDGE-A");
    let strategy_b = StrategyId::from("S-HEDGE-B");
    let position_a_id = PositionId::from("P-000-A");
    let position_b_id = PositionId::from("P-999-B");

    for (strategy_id, position_id, client_order_id, trade_id) in [
        (
            strategy_a,
            position_a_id,
            ClientOrderId::from("HEDGE-OPEN-A"),
            TradeId::new("T-HEDGE-OPEN-A"),
        ),
        (
            strategy_b,
            position_b_id,
            ClientOrderId::from("HEDGE-OPEN-B"),
            TradeId::new("T-HEDGE-OPEN-B"),
        ),
    ] {
        let opening_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_eth_usdt.id())
            .strategy_id(strategy_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .client_order_id(client_order_id)
            .build();
        let opening_fill = build_order_filled(
            opening_order.trader_id(),
            opening_order.strategy_id(),
            opening_order.instrument_id(),
            opening_order.client_order_id(),
            VenueOrderId::from(format!("V-{client_order_id}").as_str()),
            account_id,
            trade_id,
            opening_order.order_side(),
            opening_order.order_type(),
            opening_order.quantity(),
            Price::from("1000.00"),
            instrument_eth_usdt.quote_currency(),
            LiquiditySide::Taker,
            Some(position_id),
            None,
        );
        let position = Position::new(&instrument_eth_usdt, opening_fill);
        cache
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
    }

    let bid = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("1000.00"),
            Quantity::from("2.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&bid).unwrap();

    let client_order_id = ClientOrderId::from("HEDGE-RO-STRATEGY-B");
    let mut close_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .strategy_id(strategy_b)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .reduce_only(true)
        .submit(true)
        .build();
    engine.process_order(&mut close_order, account_id);

    let fill = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id == client_order_id => {
                Some(fill.clone())
            }
            _ => None,
        })
        .expect("Expected strategy B reduce-only order to fill");

    assert_eq!(fill.position_id, Some(position_b_id));
}

#[rstest]
#[case::margin_crypto(AccountType::Margin, None, "1000.00")]
#[case::cash_equity(
    AccountType::Cash,
    Some(InstrumentAny::Equity(equity_aapl())),
    "100.00"
)]
#[case::cash_binary(
    AccountType::Cash,
    Some(InstrumentAny::BinaryOption(binary_option())),
    "0.510"
)]
fn test_hedging_non_reduce_only_market_order_keeps_empty_position_id(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] account_type: AccountType,
    #[case] instrument: Option<InstrumentAny>,
    #[case] price: &str,
) {
    let instrument_eth_usdt = instrument.unwrap_or(instrument_eth_usdt);
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    cache
        .borrow_mut()
        .add_instrument(instrument_eth_usdt.clone())
        .unwrap();

    let engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Hedging,
        account_type,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );
    let mut engine = CachingEngine { engine, cache };

    let ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from(price),
            Quantity::from_decimal_dp(dec!(2), instrument_eth_usdt.size_precision()).unwrap(),
            1,
        ))
        .build();
    engine.process_order_book_delta(&ask).unwrap();

    let client_order_id = ClientOrderId::from("HEDGE-MARKET-OPEN");
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from_decimal_dp(dec!(1), instrument_eth_usdt.size_precision()).unwrap())
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);

    let fill = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id == client_order_id => {
                Some(fill.clone())
            }
            _ => None,
        })
        .expect("Expected hedging market order to fill");

    assert_eq!(fill.position_id, None);
}

#[rstest]
fn test_hedging_reduce_only_fallback_covers_short_position(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    cache
        .borrow_mut()
        .add_instrument(instrument_eth_usdt.clone())
        .unwrap();

    let engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Hedging,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let mut engine = CachingEngine {
        engine,
        cache: cache.clone(),
    };

    let position_id = PositionId::from("P-HEDGE-SHORT");
    let opening_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("HEDGE-SHORT-OPEN"))
        .build();
    let opening_fill = build_order_filled(
        opening_order.trader_id(),
        opening_order.strategy_id(),
        opening_order.instrument_id(),
        opening_order.client_order_id(),
        VenueOrderId::from("V-HEDGE-SHORT-OPEN"),
        account_id,
        TradeId::new("T-HEDGE-SHORT-OPEN"),
        opening_order.order_side(),
        opening_order.order_type(),
        opening_order.quantity(),
        Price::from("1000.00"),
        instrument_eth_usdt.quote_currency(),
        LiquiditySide::Taker,
        Some(position_id),
        None,
    );
    let position = Position::new(&instrument_eth_usdt, opening_fill);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1000.00"),
            Quantity::from("2.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&ask).unwrap();

    let client_order_id = ClientOrderId::from("HEDGE-RO-SHORT-COVER");
    let mut close_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .reduce_only(true)
        .submit(true)
        .build();
    engine.process_order(&mut close_order, account_id);

    let fill = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id == client_order_id => {
                Some(fill.clone())
            }
            _ => None,
        })
        .expect("Expected reduce-only short cover to fill");

    assert_eq!(fill.position_id, Some(position_id));
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
}

#[rstest]
fn test_hedging_reduce_only_uses_cached_position_id_before_open_position_scan(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    cache
        .borrow_mut()
        .add_instrument(instrument_eth_usdt.clone())
        .unwrap();

    let mut engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Hedging,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let position_a_id = PositionId::from("P-000-CACHED-A");
    let position_b_id = PositionId::from("P-999-CACHED-B");

    for (position_id, client_order_id, trade_id) in [
        (
            position_a_id,
            ClientOrderId::from("HEDGE-CACHED-OPEN-A"),
            TradeId::new("T-HEDGE-CACHED-A"),
        ),
        (
            position_b_id,
            ClientOrderId::from("HEDGE-CACHED-OPEN-B"),
            TradeId::new("T-HEDGE-CACHED-B"),
        ),
    ] {
        let opening_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_eth_usdt.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .client_order_id(client_order_id)
            .build();
        let opening_fill = build_order_filled(
            opening_order.trader_id(),
            opening_order.strategy_id(),
            opening_order.instrument_id(),
            opening_order.client_order_id(),
            VenueOrderId::from(format!("V-{client_order_id}").as_str()),
            account_id,
            trade_id,
            opening_order.order_side(),
            opening_order.order_type(),
            opening_order.quantity(),
            Price::from("1000.00"),
            instrument_eth_usdt.quote_currency(),
            LiquiditySide::Taker,
            Some(position_id),
            None,
        );
        let position = Position::new(&instrument_eth_usdt, opening_fill);
        cache
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
    }

    let bid = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("1000.00"),
            Quantity::from("2.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&bid).unwrap();

    let client_order_id = ClientOrderId::from("HEDGE-RO-CACHED");
    let mut close_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .reduce_only(true)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(close_order.clone(), Some(position_b_id), None, false)
        .unwrap();

    engine.process_order(&mut close_order, account_id);

    let fill = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id == client_order_id => {
                Some(fill.clone())
            }
            _ => None,
        })
        .expect("Expected reduce-only order with cached position id to fill");

    assert_eq!(fill.position_id, Some(position_b_id));
}

#[rstest]
fn test_reduce_only_stop_market_caps_cumulative_multi_level_fill(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    cache
        .borrow_mut()
        .add_instrument(instrument_eth_usdt.clone())
        .unwrap();

    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    let position_id = PositionId::new(
        format!(
            "{}-{}",
            instrument_eth_usdt.id(),
            StrategyId::test_default()
        )
        .as_str(),
    );
    let opening_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2382.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-OPEN"))
        .build();
    let opening_fill = build_order_filled(
        opening_order.trader_id(),
        opening_order.strategy_id(),
        opening_order.instrument_id(),
        opening_order.client_order_id(),
        VenueOrderId::from("V-OPEN"),
        account_id,
        TradeId::new("E-OPEN"),
        opening_order.order_side(),
        opening_order.order_type(),
        opening_order.quantity(),
        Price::from("1495.00"),
        instrument_eth_usdt.quote_currency(),
        LiquiditySide::Taker,
        Some(position_id),
        None,
    );
    let position = Position::new(&instrument_eth_usdt, opening_fill);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    let pre_trigger_bid = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("1491.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&pre_trigger_bid)
        .unwrap();

    for (order_id, price, quantity) in [
        (2, "1490.00", "1000.000"),
        (3, "1489.00", "1000.000"),
        (4, "1488.00", "1000.000"),
    ] {
        let bid = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Buy,
                Price::from(price),
                Quantity::from(quantity),
                order_id,
            ))
            .build();
        engine_l2.process_order_book_delta(&bid).unwrap();
    }

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-RO");
    let mut stop_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::from("1490.00"))
        .quantity(Quantity::from("7142.000"))
        .client_order_id(client_order_id)
        .reduce_only(true)
        .submit(true)
        .build();
    engine_l2.process_order(&mut stop_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    let trigger_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Delete)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("1491.00"),
            Quantity::from("0.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&trigger_delta).unwrap();

    let messages = get_order_event_handler_messages(&order_event_handler);
    let fills: Vec<&OrderFilled> = messages
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id == client_order_id => Some(fill),
            _ => None,
        })
        .collect();
    let updated = messages
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Updated(updated) if updated.client_order_id == client_order_id => {
                Some(updated)
            }
            _ => None,
        })
        .expect("Expected reduce-only order quantity update");

    assert_eq!(fills.len(), 3);
    assert_eq!(fills[0].last_qty, Quantity::from("1000.000"));
    assert_eq!(fills[1].last_qty, Quantity::from("1000.000"));
    assert_eq!(fills[2].last_qty, Quantity::from("382.000"));
    assert_eq!(updated.quantity, Quantity::from("2382.000"));

    let cache_ref = cache.borrow();
    let order = cache_ref
        .order(&client_order_id)
        .expect("Expected reduce-only order in cache");
    assert_eq!(order.quantity(), Quantity::from("2382.000"));
    assert_eq!(order.filled_qty(), Quantity::from("2382.000"));
    assert_eq!(order.status(), OrderStatus::Filled);
}

#[rstest]
fn test_process_market_orders_with_protection_rejeceted_and_valid(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig::builder()
        .trade_execution(false)
        .price_protection_points(600_u32)
        .build();

    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    let _ = engine_l2.process_order_book_delta(&orderbook_delta_sell);

    // Create two market orders with Protection
    // 1. Market SELL order will be rejected as the Bid Side of the book is empty
    // 2. Market BUY order will be accepted as there is an order on the Ask side of the book
    let client_order_id_market_buy = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut market_buy_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id_market_buy)
        .submit(true)
        .build();

    let client_order_id_market_sell = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut market_sell_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id_market_sell)
        .submit(true)
        .build();

    engine_l2.process_order(&mut market_sell_order, account_id);
    engine_l2.process_order(&mut market_buy_order, account_id);

    // Protection is computed at fill time (trigger-time semantics), so no OrderUpdated event
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);

    let rejected = match saved_messages.first().unwrap() {
        OrderEventAny::Rejected(rejected) => rejected,
        _ => panic!("Expected OrderRejected event in first message"),
    };
    assert_eq!(rejected.client_order_id, client_order_id_market_sell);
    assert_eq!(rejected.reason, "No market for ETHUSDT-PERP.BINANCE");

    let filled = match saved_messages.get(1).unwrap() {
        OrderEventAny::Filled(filled) => filled,
        _ => panic!("Expected Filled event in second message"),
    };
    assert_eq!(filled.client_order_id, client_order_id_market_buy);
}

#[rstest]
fn test_process_stop_orders_with_protection_both_accepted(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    // With trigger-time semantics, stop orders don't require bid/ask at submission
    // Protection is computed when the stop triggers
    let config = OrderMatchingEngineConfig::builder()
        .trade_execution(false)
        .price_protection_points(600_u32)
        .build();

    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    let _ = engine_l2.process_order_book_delta(&orderbook_delta_sell);

    // Create two Stop Market orders with Protection
    // Both are accepted because stops not triggered - protection computed at fill time
    let client_order_id_market_buy = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut market_buy_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::new(1501.0, 2))
        .client_order_id(client_order_id_market_buy)
        .submit(true)
        .build();

    let client_order_id_market_sell = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut market_sell_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::new(1499.0, 2))
        .client_order_id(client_order_id_market_sell)
        .submit(true)
        .build();

    engine_l2.process_order(&mut market_sell_order, account_id);
    engine_l2.process_order(&mut market_buy_order, account_id);

    // Both stops accepted (not triggered), protection computed at fill time
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);

    let accepted1 = match saved_messages.first().unwrap() {
        OrderEventAny::Accepted(accepted) => accepted,
        other => panic!("Expected OrderAccepted event in first message, was {other:?}"),
    };
    assert_eq!(accepted1.client_order_id, client_order_id_market_sell);

    let accepted2 = match saved_messages.get(1).unwrap() {
        OrderEventAny::Accepted(accepted) => accepted,
        other => panic!("Expected OrderAccepted event in second message, was {other:?}"),
    };
    assert_eq!(accepted2.client_order_id, client_order_id_market_buy);
}

#[rstest]
fn test_protection_filtered_fills_do_not_consume_liquidity(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    // Protection filters out fills beyond the boundary.
    // Those filtered fills should NOT count toward liquidity consumption.
    // We verify this by: order1 filters 1003, then order2 can still fill all 5 at 1003
    let config = OrderMatchingEngineConfig {
        liquidity_consumption: true,
        price_protection_points: Some(100), // 100 points = 1.00 offset
        ..Default::default()
    };

    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let bid_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("1000.00"),
            Quantity::from("100.000"),
            0,
        ))
        .build();
    let _ = engine_l2.process_order_book_delta(&bid_delta);

    // Protection = 1001 + 1.00 = 1002, so 1001/1002 pass, 1003 filtered
    let ask_delta_1 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1001.00"),
            Quantity::from("2.000"),
            1,
        ))
        .build();
    let _ = engine_l2.process_order_book_delta(&ask_delta_1);

    let ask_delta_2 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1002.00"),
            Quantity::from("5.000"),
            2,
        ))
        .build();
    let _ = engine_l2.process_order_book_delta(&ask_delta_2);

    let ask_delta_3 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1003.00"),
            Quantity::from("5.000"),
            3,
        ))
        .build();
    let _ = engine_l2.process_order_book_delta(&ask_delta_3);

    let mut order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine_l2.process_order(&mut order1, account_id);

    let messages = get_order_event_handler_messages(&order_event_handler);
    let fills1: Vec<_> = messages
        .iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();
    let total_filled_1: f64 = fills1.iter().map(|f| f.last_qty.as_f64()).sum();
    assert_eq!(
        total_filled_1, 7.0,
        "Order1 should fill 7 units (2 at 1001 + 5 at 1002)"
    );

    clear_order_event_handler_messages(&order_event_handler);

    // Order2 SELL uses bid-side (unaffected by ask-side consumption from order1)
    let mut order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("5.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
        .submit(true)
        .build();
    engine_l2.process_order(&mut order2, account_id);

    let messages = get_order_event_handler_messages(&order_event_handler);
    let fill2 = messages
        .iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .expect("Expected fill for order2");

    // Sell should fill at bid 1000, protection = 1000 - 1 = 999, so 1000 is within protection
    assert_eq!(fill2.last_qty, Quantity::from("5.000"));
    assert_eq!(fill2.last_px, Price::from("1000.00"));
}

#[rstest]
fn test_process_mark_bar_skipped_without_panic(instrument_eth_usdt: InstrumentAny) {
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };
    let mut engine = get_order_matching_engine(instrument_eth_usdt, None, None, None, Some(config));

    // Mark price bars are not supported for bar execution, they must be skipped rather than panic
    let bar_type = BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-MARK-EXTERNAL");
    let mark_bar = Bar {
        bar_type,
        open: Price::from("1500.00"),
        high: Price::from("1510.00"),
        low: Price::from("1490.00"),
        close: Price::from("1505.00"),
        volume: Quantity::from("100000.000"),
        ts_event: UnixNanos::from(1_000_000_000),
        ts_init: UnixNanos::from(1_000_000_000),
    };

    engine.process_bar(&mark_bar);

    assert!(
        engine.get_core().last.is_none(),
        "Mark price bar should be skipped and not update market state"
    );
}

#[rstest]
fn test_process_mark_bar_does_not_replace_selected_execution_bar(
    instrument_eth_usdt: InstrumentAny,
) {
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };
    let mut engine = get_order_matching_engine(instrument_eth_usdt, None, None, None, Some(config));

    let hourly_bar_type = BarType::from("ETHUSDT-PERP.BINANCE-1-HOUR-LAST-EXTERNAL");
    let first_hourly_bar = Bar {
        bar_type: hourly_bar_type,
        open: Price::from("1500.00"),
        high: Price::from("1510.00"),
        low: Price::from("1490.00"),
        close: Price::from("1505.00"),
        volume: Quantity::from("100000.000"),
        ts_event: UnixNanos::from(1_000_000_000),
        ts_init: UnixNanos::from(1_000_000_000),
    };
    let mark_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-MARK-EXTERNAL"),
        open: Price::from("1400.00"),
        high: Price::from("1410.00"),
        low: Price::from("1390.00"),
        close: Price::from("1405.00"),
        volume: Quantity::from("100000.000"),
        ts_event: UnixNanos::from(2_000_000_000),
        ts_init: UnixNanos::from(2_000_000_000),
    };
    let second_hourly_bar = Bar {
        bar_type: hourly_bar_type,
        open: Price::from("1600.00"),
        high: Price::from("1610.00"),
        low: Price::from("1590.00"),
        close: Price::from("1605.00"),
        volume: Quantity::from("100000.000"),
        ts_event: UnixNanos::from(3_000_000_000),
        ts_init: UnixNanos::from(3_000_000_000),
    };

    engine.process_bar(&first_hourly_bar);
    engine.process_bar(&mark_bar);
    engine.process_bar(&second_hourly_bar);

    assert_eq!(engine.get_core().last, Some(Price::from("1605.00")));
}

#[rstest]
#[case::monthly("ETHUSDT-PERP.BINANCE-1-MONTH-LAST-EXTERNAL")]
#[case::yearly("ETHUSDT-PERP.BINANCE-1-YEAR-LAST-EXTERNAL")]
fn test_process_long_period_bar_not_skipped(
    instrument_eth_usdt: InstrumentAny,
    #[case] bar_type: &str,
) {
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };
    let mut engine = get_order_matching_engine(instrument_eth_usdt, None, None, None, Some(config));

    let bar = Bar {
        bar_type: BarType::from(bar_type),
        open: Price::from("1500.00"),
        high: Price::from("1510.00"),
        low: Price::from("1490.00"),
        close: Price::from("1505.00"),
        volume: Quantity::from("100000.000"),
        ts_event: UnixNanos::from(1_000_000_000),
        ts_init: UnixNanos::from(1_000_000_000),
    };

    engine.process_bar(&bar);

    assert_eq!(engine.get_core().last, Some(Price::from("1505.00")));
}

// Regression: quartering bar volume at `FIXED_PRECISION` scale produced synthesized
// tick sizes whose raw values were not multiples of `10^(FIXED_PRECISION - precision)`.
// Those fills were skipped by `normalize_fill_quantity`.
#[rstest]
fn test_process_trade_bar_fills_order_with_volume_not_divisible_by_four(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let instrument = crypto_perpetual_with_size_precision(instrument_eth_usdt, 2, "0.01");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument.clone(), None, Some(cache), None, Some(config));

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1490.00"))
        .quantity(Quantity::from("0.01"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut limit_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    // Volume = 0.05 at size_precision=2: 5 units, quarter=1, remainder=1.
    // Pre-fix the synthesized close size would have raw = 5*FIXED_SCALAR/4, not
    // aligned to 10^(FIXED_PRECISION-2), and any submitted order would have its
    // fill silently dropped by `normalize_fill_quantity`.
    let bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL"),
        open: Price::from("1500.00"),
        high: Price::from("1510.00"),
        low: Price::from("1490.00"),
        close: Price::from("1505.00"),
        volume: Quantity::from("0.05"),
        ts_event: UnixNanos::from(1_000_000_000),
        ts_init: UnixNanos::from(1_000_000_000),
    };

    engine.process_bar(&bar);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fills: Vec<&OrderFilled> = saved_messages
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].client_order_id, client_order_id);
    assert_eq!(fills[0].last_qty, Quantity::from("0.01"));
    assert_eq!(fills[0].last_px, Price::from("1490.00"));
    assert_eq!(
        engine.get_core().last,
        Some(Price::from("1505.00")),
        "Bar should advance market state through to the close tick",
    );
}

#[rstest]
fn test_process_trade_bar_with_units_less_than_four_does_not_overfill(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let instrument = crypto_perpetual_with_size_precision(instrument_eth_usdt, 0, "1");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument.clone(), None, Some(cache), None, Some(config));

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1510.00"))
        .quantity(Quantity::from("6"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut limit_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    // Volume = 3 at size_precision=0: one unit funds each open/high/low path tick.
    let bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL"),
        open: Price::from("1500.00"),
        high: Price::from("1510.00"),
        low: Price::from("1490.00"),
        close: Price::from("1505.00"),
        volume: Quantity::from("3"),
        ts_event: UnixNanos::from(1_000_000_000),
        ts_init: UnixNanos::from(1_000_000_000),
    };

    engine.process_bar(&bar);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fills: Vec<&OrderFilled> = saved_messages
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();
    let total_qty = fills
        .iter()
        .map(|fill| fill.last_qty.as_decimal())
        .sum::<rust_decimal::Decimal>();

    assert_eq!(total_qty, dec!(3));
    assert!(
        fills
            .iter()
            .all(|fill| fill.client_order_id == client_order_id)
    );
    assert_eq!(
        engine.get_core().last,
        Some(Price::from("1505.00")),
        "Low-volume bar should still advance market state through to the close tick",
    );
}

#[rstest]
fn test_process_trade_bar_with_two_units_fills_orders_at_high_and_low(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let instrument = crypto_perpetual_with_size_precision(instrument_eth_usdt, 0, "1");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument.clone(), None, Some(cache), None, Some(config));

    let sell_client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let buy_client_order_id = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut sell_limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .price(Price::from("1510.00"))
        .quantity(Quantity::from("1"))
        .client_order_id(sell_client_order_id)
        .submit(true)
        .build();
    let mut buy_limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1490.00"))
        .quantity(Quantity::from("1"))
        .client_order_id(buy_client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut sell_limit_order, account_id);
    engine.process_order(&mut buy_limit_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    let bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL"),
        open: Price::from("1500.00"),
        high: Price::from("1510.00"),
        low: Price::from("1490.00"),
        close: Price::from("1505.00"),
        volume: Quantity::from("2"),
        ts_event: UnixNanos::from(1_000_000_000),
        ts_init: UnixNanos::from(1_000_000_000),
    };

    engine.process_bar(&bar);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fills: Vec<&OrderFilled> = saved_messages
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();
    let sell_fill = fills
        .iter()
        .find(|fill| fill.client_order_id == sell_client_order_id)
        .expect("expected sell order fill at bar high");
    let buy_fill = fills
        .iter()
        .find(|fill| fill.client_order_id == buy_client_order_id)
        .expect("expected buy order fill at bar low");

    assert_eq!(fills.len(), 2);
    assert_eq!(sell_fill.last_qty, Quantity::from("1"));
    assert_eq!(sell_fill.last_px, Price::from("1510.00"));
    assert_eq!(buy_fill.last_qty, Quantity::from("1"));
    assert_eq!(buy_fill.last_px, Price::from("1490.00"));
}

#[rstest]
fn test_process_trade_bar_with_three_units_fills_order_at_high(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let instrument = crypto_perpetual_with_size_precision(instrument_eth_usdt, 0, "1");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument.clone(), None, Some(cache), None, Some(config));

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .price(Price::from("1508.00"))
        .quantity(Quantity::from("1"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut limit_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    let bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL"),
        open: Price::from("1500.00"),
        high: Price::from("1510.00"),
        low: Price::from("1490.00"),
        close: Price::from("1505.00"),
        volume: Quantity::from("3"),
        ts_event: UnixNanos::from(1_000_000_000),
        ts_init: UnixNanos::from(1_000_000_000),
    };

    engine.process_bar(&bar);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fills: Vec<&OrderFilled> = saved_messages
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].client_order_id, client_order_id);
    assert_eq!(fills[0].last_qty, Quantity::from("1"));
    assert_eq!(fills[0].last_px, Price::from("1508.00"));
}

#[rstest]
fn test_process_quote_bar_with_volume_not_divisible_by_four(instrument_eth_usdt: InstrumentAny) {
    let instrument = crypto_perpetual_with_size_precision(instrument_eth_usdt, 2, "0.01");
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };
    let mut engine = get_order_matching_engine(instrument, None, None, None, Some(config));

    let ts = UnixNanos::from(1_000_000_000);
    // Bid and ask bars at matching ts_init with volumes that have non-zero remainder
    // mod 4 at size_precision=2: bid=0.07 (7 units), ask=0.09 (9 units).
    let bid_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-BID-EXTERNAL"),
        open: Price::from("1499.00"),
        high: Price::from("1500.00"),
        low: Price::from("1498.00"),
        close: Price::from("1499.50"),
        volume: Quantity::from("0.07"),
        ts_event: ts,
        ts_init: ts,
    };
    let ask_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-ASK-EXTERNAL"),
        open: Price::from("1500.00"),
        high: Price::from("1501.00"),
        low: Price::from("1499.00"),
        close: Price::from("1500.50"),
        volume: Quantity::from("0.09"),
        ts_event: ts,
        ts_init: ts,
    };

    // The bug pattern: pre-fix, the synthesized bid/ask quote sizes had unaligned
    // raw values that could fail downstream precision checks.
    engine.process_bar(&bid_bar);
    engine.process_bar(&ask_bar);

    assert_eq!(
        (
            engine.get_core().bid,
            engine.get_core().ask,
            engine.best_bid_price(),
            engine.best_ask_price(),
        ),
        (
            Some(Price::from("1499.50")),
            Some(Price::from("1500.50")),
            Some(Price::from("1499.50")),
            Some(Price::from("1500.50")),
        )
    );
    assert_eq!(
        (
            engine.get_book().best_bid_size(),
            engine.get_book().best_ask_size(),
        ),
        (Some(Quantity::from("0.04")), Some(Quantity::from("0.03")))
    );
}

#[rstest]
fn test_process_quote_bar_with_one_unit_updates_close(instrument_eth_usdt: InstrumentAny) {
    let instrument = crypto_perpetual_with_size_precision(instrument_eth_usdt, 0, "1");
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };
    let mut engine = get_order_matching_engine(instrument, None, None, None, Some(config));

    let ts = UnixNanos::from(1_000_000_000);
    let bid_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-BID-EXTERNAL"),
        open: Price::from("1500.00"),
        high: Price::from("1510.00"),
        low: Price::from("1490.00"),
        close: Price::from("1505.00"),
        volume: Quantity::from("1"),
        ts_event: ts,
        ts_init: ts,
    };
    let ask_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-ASK-EXTERNAL"),
        open: Price::from("1501.00"),
        high: Price::from("1511.00"),
        low: Price::from("1491.00"),
        close: Price::from("1506.00"),
        volume: Quantity::from("1"),
        ts_event: ts,
        ts_init: ts,
    };

    engine.process_bar(&bid_bar);
    engine.process_bar(&ask_bar);

    assert_eq!(engine.get_core().bid, Some(Price::from("1505.00")));
    assert_eq!(engine.get_core().ask, Some(Price::from("1506.00")));
}

#[rstest]
fn test_process_quote_bar_with_asymmetric_units_updates_positive_sides(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let instrument = crypto_perpetual_with_size_precision(instrument_eth_usdt, 0, "1");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument.clone(), None, Some(cache), None, Some(config));

    let sell_client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let buy_client_order_id = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut sell_limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .price(Price::from("1510.00"))
        .quantity(Quantity::from("1"))
        .client_order_id(sell_client_order_id)
        .submit(true)
        .build();
    let mut buy_limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1506.00"))
        .quantity(Quantity::from("1"))
        .client_order_id(buy_client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut sell_limit_order, account_id);
    engine.process_order(&mut buy_limit_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    let ts = UnixNanos::from(1_000_000_000);
    let bid_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-BID-EXTERNAL"),
        open: Price::from("1500.00"),
        high: Price::from("1510.00"),
        low: Price::from("1490.00"),
        close: Price::from("1505.00"),
        volume: Quantity::from("3"),
        ts_event: ts,
        ts_init: ts,
    };
    let ask_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-ASK-EXTERNAL"),
        open: Price::from("1501.00"),
        high: Price::from("1511.00"),
        low: Price::from("1491.00"),
        close: Price::from("1506.00"),
        volume: Quantity::from("1"),
        ts_event: ts,
        ts_init: ts,
    };

    engine.process_bar(&bid_bar);
    engine.process_bar(&ask_bar);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fills: Vec<&OrderFilled> = saved_messages
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();
    let sell_fill = fills
        .iter()
        .find(|fill| fill.client_order_id == sell_client_order_id)
        .expect("expected sell order fill at bar high bid");
    let buy_fill = fills
        .iter()
        .find(|fill| fill.client_order_id == buy_client_order_id)
        .expect("expected buy order fill at bar close ask");

    assert_eq!(fills.len(), 2);
    assert_eq!(sell_fill.last_qty, Quantity::from("1"));
    assert_eq!(sell_fill.last_px, Price::from("1510.00"));
    assert_eq!(buy_fill.last_qty, Quantity::from("1"));
    assert_eq!(buy_fill.last_px, Price::from("1506.00"));
    assert_eq!(engine.get_core().bid, Some(Price::from("1490.00")));
    assert_eq!(engine.get_core().ask, Some(Price::from("1506.00")));
}

#[rstest]
fn test_process_quote_bar_with_zero_ask_volume_clears_previous_ask(
    instrument_eth_usdt: InstrumentAny,
) {
    let instrument = crypto_perpetual_with_size_precision(instrument_eth_usdt, 0, "1");
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };
    let mut engine = get_order_matching_engine(instrument, None, None, None, Some(config));

    let first_ts = UnixNanos::from(1_000_000_000);
    let first_bid_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-BID-EXTERNAL"),
        open: Price::from("1498.00"),
        high: Price::from("1500.00"),
        low: Price::from("1497.00"),
        close: Price::from("1499.00"),
        volume: Quantity::from("1"),
        ts_event: first_ts,
        ts_init: first_ts,
    };
    let first_ask_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-ASK-EXTERNAL"),
        open: Price::from("1499.00"),
        high: Price::from("1501.00"),
        low: Price::from("1498.00"),
        close: Price::from("1500.00"),
        volume: Quantity::from("1"),
        ts_event: first_ts,
        ts_init: first_ts,
    };

    engine.process_bar(&first_bid_bar);
    engine.process_bar(&first_ask_bar);

    assert_eq!(engine.best_bid_price(), Some(Price::from("1499.00")));
    assert_eq!(engine.best_ask_price(), Some(Price::from("1500.00")));

    let second_ts = UnixNanos::from(2_000_000_000);
    let second_bid_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-BID-EXTERNAL"),
        open: Price::from("1600.00"),
        high: Price::from("1610.00"),
        low: Price::from("1590.00"),
        close: Price::from("1605.00"),
        volume: Quantity::from("3"),
        ts_event: second_ts,
        ts_init: second_ts,
    };
    let second_ask_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-ASK-EXTERNAL"),
        open: Price::from("1601.00"),
        high: Price::from("1611.00"),
        low: Price::from("1591.00"),
        close: Price::from("1606.00"),
        volume: Quantity::from("0"),
        ts_event: second_ts,
        ts_init: second_ts,
    };

    engine.process_bar(&second_bid_bar);
    engine.process_bar(&second_ask_bar);

    assert_eq!(engine.best_bid_price(), Some(Price::from("1590.00")));
    assert_eq!(engine.best_ask_price(), None);
    assert_eq!(engine.get_core().bid, Some(Price::from("1590.00")));
    assert_eq!(engine.get_core().ask, None);
}

#[rstest]
fn test_process_quote_bar_with_zero_close_side_does_not_cross_book(
    instrument_eth_usdt: InstrumentAny,
) {
    let instrument = crypto_perpetual_with_size_precision(instrument_eth_usdt, 0, "1");
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };
    let mut engine = get_order_matching_engine(instrument, None, None, None, Some(config));

    let ts = UnixNanos::from(1_000_000_000);
    let bid_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-BID-EXTERNAL"),
        open: Price::from("1500.00"),
        high: Price::from("1510.00"),
        low: Price::from("1490.00"),
        close: Price::from("1505.00"),
        volume: Quantity::from("8"),
        ts_event: ts,
        ts_init: ts,
    };
    let ask_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-ASK-EXTERNAL"),
        open: Price::from("1501.00"),
        high: Price::from("1511.00"),
        low: Price::from("1491.00"),
        close: Price::from("1506.00"),
        volume: Quantity::from("3"),
        ts_event: ts,
        ts_init: ts,
    };

    engine.process_bar(&bid_bar);
    engine.process_bar(&ask_bar);

    assert_eq!(engine.best_bid_price(), Some(Price::from("1505.00")));
    assert_eq!(engine.best_ask_price(), None);
    assert_eq!(engine.get_core().bid, Some(Price::from("1505.00")));
    assert_eq!(engine.get_core().ask, None);
}

#[rstest]
fn test_process_quote_bar_with_two_units_fills_orders_at_high_and_low(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let instrument = crypto_perpetual_with_size_precision(instrument_eth_usdt, 0, "1");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument.clone(), None, Some(cache), None, Some(config));

    let sell_client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let buy_client_order_id = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut sell_limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .price(Price::from("1510.00"))
        .quantity(Quantity::from("1"))
        .client_order_id(sell_client_order_id)
        .submit(true)
        .build();
    let mut buy_limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1491.00"))
        .quantity(Quantity::from("1"))
        .client_order_id(buy_client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut sell_limit_order, account_id);
    engine.process_order(&mut buy_limit_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    let ts = UnixNanos::from(1_000_000_000);
    let bid_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-BID-EXTERNAL"),
        open: Price::from("1500.00"),
        high: Price::from("1510.00"),
        low: Price::from("1490.00"),
        close: Price::from("1505.00"),
        volume: Quantity::from("2"),
        ts_event: ts,
        ts_init: ts,
    };
    let ask_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-ASK-EXTERNAL"),
        open: Price::from("1501.00"),
        high: Price::from("1511.00"),
        low: Price::from("1491.00"),
        close: Price::from("1506.00"),
        volume: Quantity::from("2"),
        ts_event: ts,
        ts_init: ts,
    };

    engine.process_bar(&bid_bar);
    engine.process_bar(&ask_bar);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fills: Vec<&OrderFilled> = saved_messages
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();
    let sell_fill = fills
        .iter()
        .find(|fill| fill.client_order_id == sell_client_order_id)
        .expect("expected sell order fill at bar high bid");
    let buy_fill = fills
        .iter()
        .find(|fill| fill.client_order_id == buy_client_order_id)
        .expect("expected buy order fill at bar low ask");

    assert_eq!(fills.len(), 2);
    assert_eq!(sell_fill.last_qty, Quantity::from("1"));
    assert_eq!(sell_fill.last_px, Price::from("1510.00"));
    assert_eq!(buy_fill.last_qty, Quantity::from("1"));
    assert_eq!(buy_fill.last_px, Price::from("1491.00"));
    assert_eq!(engine.get_core().bid, Some(Price::from("1490.00")));
    assert_eq!(engine.get_core().ask, Some(Price::from("1491.00")));
}

#[rstest]
fn test_modify_partially_filled_order_quantity_below_filled_rejected(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    // Tests that modifying a partially filled order to a quantity below filled_qty is rejected

    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    // Add SELL limit orderbook delta with partial liquidity
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("0.500"), // Only 0.5 available
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // Create BUY LIMIT order that will be partially filled
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1500.00")) // Match at ask to get partial fill
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut limit_order, account_id);

    // Order should be accepted and partially filled (0.5 of 1.0)
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2);
    let event1 = saved_messages.first().unwrap();
    assert!(
        matches!(event1, OrderEventAny::Accepted(_)),
        "Expected OrderAccepted"
    );
    let event2 = saved_messages.get(1).unwrap();
    let fill = match event2 {
        OrderEventAny::Filled(filled) => filled,
        _ => panic!("Expected OrderFilled event"),
    };
    assert_eq!(fill.last_qty, Quantity::from("0.500"));

    // Clear messages before modify
    clear_order_event_handler_messages(&order_event_handler);

    // Attempt to modify quantity to 0.4, which is below filled_qty of 0.5
    let modify_order_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id,
        Some(VenueOrderId::from("V1")),
        Some(Quantity::from("0.400")), // Below filled quantity
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    engine_l2.process_modify(&modify_order_command, account_id);

    // Should receive OrderModifyRejected
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 1);
    let event = saved_messages.first().unwrap();
    let rejected = match event {
        OrderEventAny::ModifyRejected(rejected) => rejected,
        _ => panic!("Expected OrderModifyRejected event, was {event:?}"),
    };
    assert_eq!(rejected.client_order_id, client_order_id);
    assert!(rejected.reason.contains("below filled quantity"));
}

#[rstest]
#[case("0.600", None, Some("0.400"))]
#[case("1.000", None, None)]
#[case("0.600", Some("0.400"), None)]
#[case("0.600", Some("0.600"), None)]
fn test_ouo_sibling_adjusted_after_resolving_order_fill(
    #[values("1495", "1495.00")] sibling_price: &str,
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] fill_qty: &str,
    #[case] sibling_filled_qty: Option<&str>,
    #[case] expected_sibling_quantity: Option<&str>,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let engine_config = OrderMatchingEngineConfig {
        support_contingent_orders: true,
        ..Default::default()
    };
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        Some(engine_config),
    );

    let client_order_id_resolving = ClientOrderId::from("O-19700101-000000-001-001-1");
    let client_order_id_sibling = ClientOrderId::from("O-19700101-000000-001-001-2");

    let mut resolving_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id_resolving)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![client_order_id_sibling])
        .submit(true)
        .build();

    let mut sibling_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from(sibling_price))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id_sibling)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![client_order_id_resolving])
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_order(resolving_order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(sibling_order.clone(), None, None, false)
        .unwrap();

    engine_l2.process_order(&mut resolving_order, account_id);
    engine_l2.process_order(&mut sibling_order, account_id);

    if let Some(sibling_filled_qty) = sibling_filled_qty {
        let sibling_order = cache
            .borrow()
            .order(&client_order_id_sibling)
            .map(|order| order.clone())
            .unwrap();
        let sibling_filled = build_order_filled(
            sibling_order.trader_id(),
            sibling_order.strategy_id(),
            sibling_order.instrument_id(),
            sibling_order.client_order_id(),
            sibling_order.venue_order_id().unwrap(),
            sibling_order.account_id().unwrap(),
            TradeId::from("T-SIBLING-001"),
            sibling_order.order_side(),
            sibling_order.order_type(),
            Quantity::from(sibling_filled_qty),
            sibling_order.price().unwrap(),
            instrument_eth_usdt.quote_currency(),
            LiquiditySide::Maker,
            None,
            None,
        );
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Filled(sibling_filled))
            .unwrap();
    }

    clear_order_event_handler_messages(&order_event_handler);

    let fill_qty = Quantity::from(fill_qty);
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            fill_qty,
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(saved_messages.len(), 2, "events: {saved_messages:?}");

    let fill = match saved_messages.first().unwrap() {
        OrderEventAny::Filled(filled) => filled,
        event => panic!("Expected OrderFilled event, was {event:?}"),
    };
    assert_eq!(fill.client_order_id, client_order_id_resolving);
    assert_eq!(fill.last_qty, fill_qty);

    match expected_sibling_quantity {
        Some(quantity) => {
            let updated = match saved_messages.get(1).unwrap() {
                OrderEventAny::Updated(updated) => updated,
                event => panic!("Expected OrderUpdated event, was {event:?}"),
            };
            assert_eq!(updated.client_order_id, client_order_id_sibling);
            assert_eq!(updated.quantity, Quantity::from(quantity));
        }
        None => {
            let canceled = match saved_messages.get(1).unwrap() {
                OrderEventAny::Canceled(canceled) => canceled,
                event => panic!("Expected OrderCanceled event, was {event:?}"),
            };
            assert_eq!(canceled.client_order_id, client_order_id_sibling);
        }
    }
}

#[rstest]
#[case("0.600", None, None, true)]
#[case("1.000", Some("1495.00"), Some("0.400"), false)]
fn test_ouo_child_cancelled_after_parent_modify(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
    #[case] modify_quantity: &str,
    #[case] modify_price: Option<&str>,
    #[case] contingent_filled_qty: Option<&str>,
    #[case] expect_primary_cancel: bool,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let engine_config = OrderMatchingEngineConfig {
        support_contingent_orders: true,
        ..Default::default()
    };
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        Some(engine_config),
    );

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("0.600"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    let orderbook_delta_buy = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("1400.00"),
            Quantity::from("1.000"),
            2,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_buy)
        .unwrap();

    let client_order_id_primary = ClientOrderId::from("O-19700101-000000-001-001-1");
    let client_order_id_contingent = ClientOrderId::from("O-19700101-000000-001-001-2");

    let mut primary_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id_primary)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![client_order_id_contingent])
        .submit(true)
        .build();

    // Use a stop price far below bid to avoid "in the market" rejection
    let mut contingent_stop_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::from("1380.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id_contingent)
        .linked_order_ids(vec![client_order_id_primary])
        .contingency_type(ContingencyType::Ouo)
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_order(primary_order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(contingent_stop_order.clone(), None, None, false)
        .unwrap();

    engine_l2.process_order(&mut primary_order, account_id);
    engine_l2.process_order(&mut contingent_stop_order, account_id);

    if let Some(contingent_filled_qty) = contingent_filled_qty {
        let contingent_stop_order = cache
            .borrow()
            .order(&client_order_id_contingent)
            .map(|order| order.clone())
            .unwrap();
        let contingent_filled = build_order_filled(
            contingent_stop_order.trader_id(),
            contingent_stop_order.strategy_id(),
            contingent_stop_order.instrument_id(),
            contingent_stop_order.client_order_id(),
            contingent_stop_order.venue_order_id().unwrap(),
            contingent_stop_order.account_id().unwrap(),
            TradeId::from("T-CONTINGENT-001"),
            contingent_stop_order.order_side(),
            contingent_stop_order.order_type(),
            Quantity::from(contingent_filled_qty),
            contingent_stop_order.trigger_price().unwrap(),
            instrument_eth_usdt.quote_currency(),
            LiquiditySide::Maker,
            None,
            None,
        );
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::Filled(contingent_filled))
            .unwrap();
    }

    clear_order_event_handler_messages(&order_event_handler);

    let modify_order_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id_primary,
        Some(VenueOrderId::from("V1")),
        Some(Quantity::from(modify_quantity)),
        modify_price.map(Price::from),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    let pending = Rc::new(RefCell::new(Vec::new()));
    if deferred {
        let events = pending.clone();
        engine_l2.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
    }
    engine_l2.process_modify(&modify_order_command, account_id);

    for event in pending.borrow_mut().drain(..) {
        msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), event);
    }

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let expected_message_count = if expect_primary_cancel { 3 } else { 2 };
    assert_eq!(
        saved_messages.len(),
        expected_message_count,
        "events: {saved_messages:?}",
    );

    let event1 = saved_messages.first().unwrap();
    let updated_primary = match event1 {
        OrderEventAny::Updated(updated) => updated,
        _ => panic!("Expected OrderUpdated event for primary"),
    };
    assert_eq!(updated_primary.client_order_id, client_order_id_primary);
    assert_eq!(updated_primary.quantity, Quantity::from(modify_quantity));

    let event2 = saved_messages.get(1).unwrap();
    let cancelled_child = match event2 {
        OrderEventAny::Canceled(cancelled) => cancelled,
        _ => panic!("Expected OrderCanceled event for contingent, was {event2:?}"),
    };
    assert_eq!(cancelled_child.client_order_id, client_order_id_contingent);

    if expect_primary_cancel {
        let event3 = saved_messages.get(2).unwrap();
        let cancelled_primary = match event3 {
            OrderEventAny::Canceled(cancelled) => cancelled,
            _ => panic!("Expected OrderCanceled event for primary, was {event3:?}"),
        };
        assert_eq!(cancelled_primary.client_order_id, client_order_id_primary);
    }

    assert!(!engine_l2.order_exists(client_order_id_contingent));
    assert_eq!(
        engine_l2.order_exists(client_order_id_primary),
        !expect_primary_cancel
    );
}

#[rstest]
#[case(OrderSide::Buy)]
#[case(OrderSide::Sell)]
fn test_liquidity_consumption_tracks_fills_at_price_level(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] order_side: OrderSide,
) {
    let config = OrderMatchingEngineConfig {
        liquidity_consumption: true,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let orderbook_delta_buy = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("900.00"),
            Quantity::from("100.000"),
            100,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_buy)
        .unwrap();

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1000.00"),
            Quantity::from("100.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // 3 orders request 130 total but only 100 available
    let mut order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .quantity(Quantity::from("30.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine_l2.process_order(&mut order1, account_id);

    let mut order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .quantity(Quantity::from("50.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
        .submit(true)
        .build();
    engine_l2.process_order(&mut order2, account_id);

    let mut order3 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .quantity(Quantity::from("50.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-3"))
        .submit(true)
        .build();
    engine_l2.process_order(&mut order3, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let filled_events: Vec<_> = saved_messages
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();

    assert_eq!(filled_events.len(), 3);
    assert_eq!(filled_events[0].last_qty, Quantity::from("30.000"));
    assert_eq!(filled_events[1].last_qty, Quantity::from("50.000"));
    assert_eq!(filled_events[2].last_qty, Quantity::from("20.000"));
}

#[rstest]
#[case(OrderSide::Buy, OrderSide::Sell)]
#[case(OrderSide::Sell, OrderSide::Buy)]
fn test_liquidity_consumption_resets_on_fresh_data(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] order_side: OrderSide,
    #[case] book_side: OrderSide,
) {
    let config = OrderMatchingEngineConfig {
        liquidity_consumption: true,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let liquidity_price = if book_side == OrderSide::Sell {
        Price::from("1000.00")
    } else {
        Price::from("900.00")
    };

    // Opposite side liquidity for valid spread
    let opposite_price = if book_side == OrderSide::Sell {
        Price::from("900.00")
    } else {
        Price::from("1000.00")
    };

    let orderbook_delta_opposite = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            if book_side == OrderSide::Sell {
                OrderSide::Buy
            } else {
                OrderSide::Sell
            },
            opposite_price,
            Quantity::from("100.000"),
            100,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_opposite)
        .unwrap();

    let orderbook_delta_target = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            book_side,
            liquidity_price,
            Quantity::from("50.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_target)
        .unwrap();

    let mut order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .quantity(Quantity::from("50.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine_l2.process_order(&mut order1, account_id);

    // Update triggers consumption reset
    let orderbook_delta_update = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Update)
        .book_order(BookOrder::new(
            book_side,
            liquidity_price,
            Quantity::from("80.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_update)
        .unwrap();

    let mut order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .quantity(Quantity::from("60.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
        .submit(true)
        .build();
    engine_l2.process_order(&mut order2, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let filled_events: Vec<_> = saved_messages
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();

    assert_eq!(filled_events.len(), 2);
    assert_eq!(filled_events[0].last_qty, Quantity::from("50.000"));
    assert_eq!(filled_events[1].last_qty, Quantity::from("60.000"));
}

#[rstest]
#[case(OrderSide::Buy)]
#[case(OrderSide::Sell)]
fn test_liquidity_consumption_off_allows_repeated_fills(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] order_side: OrderSide,
) {
    let config = OrderMatchingEngineConfig {
        liquidity_consumption: false,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let orderbook_delta_buy = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("900.00"),
            Quantity::from("50.000"),
            100,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_buy)
        .unwrap();

    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1000.00"),
            Quantity::from("50.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    // Both orders fill 50 each despite only 50 displayed (no consumption tracking)
    let mut order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .quantity(Quantity::from("50.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine_l2.process_order(&mut order1, account_id);

    let mut order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .quantity(Quantity::from("50.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
        .submit(true)
        .build();
    engine_l2.process_order(&mut order2, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let filled_events: Vec<_> = saved_messages
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();

    assert_eq!(filled_events.len(), 2);
    assert_eq!(filled_events[0].last_qty, Quantity::from("50.000"));
    assert_eq!(filled_events[1].last_qty, Quantity::from("50.000"));
}

/// Regression test for liquidity consumption not resetting when unrelated levels change.
///
/// Bug scenario: When multiple levels exist, consuming all liquidity at those levels,
/// then DELETING a "better" price level should NOT reset consumption at "worse" levels.
/// Previously, consumption tracking used cumulative quantity which caused incorrect
/// resets when any better-priced level changed.
///
/// For BUY: deleting lower ask shouldn't reset higher asks
/// For SELL: deleting higher bid shouldn't reset lower bids
#[rstest]
#[case(OrderSide::Buy, OrderSide::Sell)]
#[case(OrderSide::Sell, OrderSide::Buy)]
fn test_liquidity_consumption_unchanged_levels_stay_depleted(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] order_side: OrderSide,
    #[case] book_side: OrderSide,
) {
    let config = OrderMatchingEngineConfig {
        liquidity_consumption: true,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    // Price levels depend on which side we're testing
    // BUY order crosses asks: 1000 (best) -> 1001 -> 1002 (worst)
    // SELL order crosses bids: 1002 (best) -> 1001 -> 1000 (worst)
    let (prices, opposite_price, best_price) = if order_side == OrderSide::Buy {
        (
            [
                Price::from("1000.00"),
                Price::from("1001.00"),
                Price::from("1002.00"),
            ],
            Price::from("900.00"),
            Price::from("1000.00"),
        )
    } else {
        (
            [
                Price::from("1002.00"),
                Price::from("1001.00"),
                Price::from("1000.00"),
            ],
            Price::from("1100.00"),
            Price::from("1002.00"),
        )
    };

    let opposite_side_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            order_side,
            opposite_price,
            Quantity::from("1000.000"),
            100,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&opposite_side_delta)
        .unwrap();

    let delta1 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            book_side,
            prices[0],
            Quantity::from("200.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&delta1).unwrap();

    let delta2 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            book_side,
            prices[1],
            Quantity::from("812.000"),
            2,
        ))
        .build();
    engine_l2.process_order_book_delta(&delta2).unwrap();

    let delta3 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            book_side,
            prices[2],
            Quantity::from("1012.000"),
            3,
        ))
        .build();
    engine_l2.process_order_book_delta(&delta3).unwrap();

    let mut order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .quantity(Quantity::from("2024.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine_l2.process_order(&mut order1, account_id);

    let delete_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Delete)
        .book_order(BookOrder::new(
            book_side,
            best_price,
            Quantity::from("0.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&delete_delta).unwrap();

    let mut order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .quantity(Quantity::from("100.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
        .submit(true)
        .build();
    engine_l2.process_order(&mut order2, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let filled_events: Vec<_> = saved_messages
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();

    let order1_fills: Vec<_> = filled_events
        .iter()
        .filter(|f| f.client_order_id.as_str().ends_with("-1"))
        .collect();
    let order2_fill_count = filled_events
        .iter()
        .filter(|f| f.client_order_id.as_str().ends_with("-2"))
        .count();

    assert_eq!(
        order1_fills.len(),
        3,
        "First order should fill at all 3 levels"
    );
    let total_fill_qty: f64 = order1_fills.iter().map(|f| f.last_qty.as_f64()).sum();
    assert!(
        (total_fill_qty - 2024.0).abs() < 0.001,
        "First order should consume total 2024 units"
    );

    assert_eq!(
        order2_fill_count, 0,
        "Second order should not fill - unchanged levels should stay depleted"
    );
}

/// Regression test for stop-limit double-accept bug.
/// When a stop-limit order triggers but doesn't immediately fill, it should only be
/// accepted once, not twice.
#[rstest]
fn test_stop_limit_triggered_not_filled_single_accept(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    // Add sell order at 1500
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");

    // Create stop-limit order: triggers at 1495 (below ask 1500), limit 1490 (not immediately filled)
    let mut stop_order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1495.00"))
        .price(Price::from("1490.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine_l2.process_order(&mut stop_order, account_id);

    // Verify: should have exactly 1 Accepted event and 1 Triggered event
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let accepted_count = saved_messages
        .iter()
        .filter(|e| matches!(e, OrderEventAny::Accepted(_)))
        .count();

    assert_eq!(
        accepted_count, 1,
        "Expected exactly 1 Accepted event, was {accepted_count} (double-accept bug)"
    );
    assert_eq!(
        saved_messages.len(),
        2,
        "Expected Accepted + Triggered events"
    );

    // Verify order exists in core exactly once
    let orders = engine_l2.get_core().get_orders();
    let matching_order_count = orders
        .iter()
        .filter(|o| o.client_order_id == client_order_id)
        .count();
    assert_eq!(
        matching_order_count, 1,
        "Order should exist exactly once in core"
    );
}

/// Regression test for order modify persistence bug.
/// When an order is modified, the new price should persist to the core
/// and be used for subsequent matching.
#[rstest]
#[case::lower("1", "1495")]
#[case::equal("1.000", "1495.00")]
fn test_modify_limit_order_price_persists_to_core(
    #[case] quantity: &str,
    #[case] price: &str,
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, Some(cache), None, None);

    // Add sell order at 1500
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");

    // Create limit buy at 1490 (below ask, won't fill)
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1490.00"))
        .quantity(Quantity::from(quantity))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine_l2.process_order(&mut limit_order, account_id);

    // Verify order is in core at original price
    let order_in_core = engine_l2.get_core().get_order(client_order_id).unwrap();
    assert_eq!(order_in_core.limit_price, Some(Price::from("1490.00")));

    clear_order_event_handler_messages(&order_event_handler);

    // Modify order to new price 1495 (still below ask, won't fill)
    let modify_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id,
        Some(VenueOrderId::from("V1")),
        Some(Quantity::from(quantity)),
        Some(Price::from(price)),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );

    engine_l2.process_modify(&modify_command, account_id);

    // Verify: order in core should have new price
    let order_in_core = engine_l2.get_core().get_order(client_order_id).unwrap();
    assert_eq!(
        order_in_core.limit_price,
        Some(Price::from("1495.00")),
        "Modified price should persist to core"
    );
}

/// Regression test for rejected modify not changing book priority.
/// When a modify is rejected (e.g., invalid precision), the order should remain
/// unchanged in the book without affecting its time priority.
#[rstest]
fn test_rejected_modify_does_not_change_book_priority(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    // Add sell order at 1500
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");

    // Create limit buy at 1490 (below ask, won't fill)
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1490.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine_l2.process_order(&mut limit_order, account_id);

    // Get initial order count in core
    let initial_order_count = engine_l2.get_core().get_orders().len();

    clear_order_event_handler_messages(&order_event_handler);

    // Try to modify with invalid precision (instrument has 2 decimal places for price)
    let modify_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id,
        Some(VenueOrderId::from("V1")),
        Some(Quantity::from("1.000")),
        Some(Price::from("1495.12345")), // Invalid precision
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );

    engine_l2.process_modify(&modify_command, account_id);

    // Verify: modify should be rejected
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let rejected_count = saved_messages
        .iter()
        .filter(|e| matches!(e, OrderEventAny::ModifyRejected(_)))
        .count();
    assert_eq!(rejected_count, 1, "Modify should be rejected");

    // Verify: order should still be in core with original price
    let order_in_core = engine_l2.get_core().get_order(client_order_id).unwrap();
    assert_eq!(
        order_in_core.limit_price,
        Some(Price::from("1490.00")),
        "Order price should be unchanged after rejected modify"
    );

    // Verify: order count unchanged (not deleted and re-added)
    let final_order_count = engine_l2.get_core().get_orders().len();
    assert_eq!(
        initial_order_count, final_order_count,
        "Order count should be unchanged"
    );
}

/// Regression test for netting mode position ID.
/// In netting mode, fills should not have a `venue_position_id`.
#[rstest]
fn test_netting_mode_fills_have_no_position_id(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    // Create engine in netting mode (default)
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    // Add sell order at 1500
    let orderbook_delta_sell = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2
        .process_order_book_delta(&orderbook_delta_sell)
        .unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");

    // Create market buy that will fill
    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine_l2.process_order(&mut market_order, account_id);

    // Get fill event
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fill_event = saved_messages
        .iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .expect("Expected a fill event");

    // In netting mode, position_id should be None
    assert!(
        fill_event.position_id.is_none(),
        "Netting mode fills should have position_id = None"
    );
}

// NOTE: Trade consumption tests are in Python (test_matching_engine.py) because the Rust
// matching engine's handler mechanism for filling resting orders via iteration is not yet
// implemented (marked TBD in engine.rs). The trade consumption tracking code in
// determine_limit_price_and_volume is ready but can't be exercised until handlers are wired up.

/// Tests `MarketIfTouched` orders fill at trigger price during simulated bar processing.
///
/// Manually triggers the stop order because the handler mechanism is TBD. Liquidity consumption
/// must not discard fills at trigger prices where no book liquidity exists (gap scenario).
#[rstest]
fn test_market_if_touched_fills_at_trigger_price(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    #[values(OrderSide::Buy, OrderSide::Sell)] order_side: OrderSide,
    #[values(false, true)] liquidity_consumption: bool,
) {
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        liquidity_consumption,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let bar_type = BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL");
    let init_bar = Bar {
        bar_type,
        open: Price::from("1500.00"),
        high: Price::from("1510.00"),
        low: Price::from("1490.00"),
        close: Price::from("1500.00"),
        volume: Quantity::from("100.000"),
        ts_event: UnixNanos::from(1_000_000_000),
        ts_init: UnixNanos::from(1_000_000_000),
    };
    engine.process_bar(&init_bar);
    clear_order_event_handler_messages(&order_event_handler);

    let trigger_price = match order_side {
        OrderSide::Buy => Price::from("1480.00"),
        OrderSide::Sell => Price::from("1520.00"),
    };

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut mit_order = OrderTestBuilder::new(OrderType::MarketIfTouched)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .trigger_price(trigger_price)
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut mit_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    engine.set_fill_at_market(false);
    engine.trigger_stop_order(client_order_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);

    let [OrderEventAny::Filled(fill)] = saved_messages.as_slice() else {
        panic!("Expected exactly one fill, received {saved_messages:?}");
    };

    assert_eq!(fill.client_order_id, client_order_id);
    assert_eq!(fill.order_side, order_side);
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
    assert_eq!(fill.last_px, trigger_price);
}

/// Regression test for liquidity consumption tracking at multiple price levels.
///
/// When an order fills across multiple price levels, consumption must be tracked
/// separately at each original book price level. This test verifies that after
/// consuming liquidity at multiple levels, subsequent orders cannot access that
/// consumed liquidity.
#[rstest]
#[case(OrderSide::Buy)]
#[case(OrderSide::Sell)]
fn test_liquidity_consumption_tracks_fills_at_multiple_price_levels(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] order_side: OrderSide,
) {
    let config = OrderMatchingEngineConfig {
        liquidity_consumption: true,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    if order_side == OrderSide::Buy {
        let bid_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Buy,
                Price::from("900.00"),
                Quantity::from("1000.000"),
                100,
            ))
            .build();
        engine_l2.process_order_book_delta(&bid_delta).unwrap();

        let ask1 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Sell,
                Price::from("999.00"),
                Quantity::from("50.000"),
                1,
            ))
            .build();
        engine_l2.process_order_book_delta(&ask1).unwrap();

        let ask2 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Sell,
                Price::from("1000.00"),
                Quantity::from("50.000"),
                2,
            ))
            .build();
        engine_l2.process_order_book_delta(&ask2).unwrap();

        let ask3 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Sell,
                Price::from("1001.00"),
                Quantity::from("100.000"),
                3,
            ))
            .build();
        engine_l2.process_order_book_delta(&ask3).unwrap();
    } else {
        let ask_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Sell,
                Price::from("1100.00"),
                Quantity::from("1000.000"),
                100,
            ))
            .build();
        engine_l2.process_order_book_delta(&ask_delta).unwrap();

        let bid1 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Buy,
                Price::from("1001.00"),
                Quantity::from("50.000"),
                1,
            ))
            .build();
        engine_l2.process_order_book_delta(&bid1).unwrap();

        let bid2 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Buy,
                Price::from("1000.00"),
                Quantity::from("50.000"),
                2,
            ))
            .build();
        engine_l2.process_order_book_delta(&bid2).unwrap();

        let bid3 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Buy,
                Price::from("999.00"),
                Quantity::from("100.000"),
                3,
            ))
            .build();
        engine_l2.process_order_book_delta(&bid3).unwrap();
    }

    let limit_price = Price::from("1000.00");

    let mut order1 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .price(limit_price)
        .quantity(Quantity::from("100.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine_l2.process_order(&mut order1, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let order1_fills: Vec<_> = saved_messages
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id.as_str().ends_with("-1") => {
                Some((fill.last_px, fill.last_qty))
            }
            _ => None,
        })
        .collect();

    let expected_prices = match order_side {
        OrderSide::Buy => ["999.00", "1000.00"],
        OrderSide::Sell => ["1001.00", "1000.00"],
    };

    let expected_order1_fills = expected_prices
        .into_iter()
        .map(|price| (Price::from(price), Quantity::from("50.000")))
        .collect::<Vec<_>>();

    assert_eq!(order1_fills, expected_order1_fills);

    clear_order_event_handler_messages(&order_event_handler);

    let mut order2 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .price(limit_price)
        .quantity(Quantity::from("50.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
        .submit(true)
        .build();
    engine_l2.process_order(&mut order2, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let order2_fills: Vec<_> = saved_messages
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id.as_str().ends_with("-2") => {
                Some(fill)
            }
            _ => None,
        })
        .collect();

    assert!(
        order2_fills.is_empty(),
        "Second order should not fill because both price levels were consumed, received {order2_fills:?}"
    );
}

#[rstest]
fn test_limit_order_outcome_when_liquidity_consumption_exhausts_fills(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[values(OrderSide::Buy, OrderSide::Sell)] order_side: OrderSide,
    #[values(TimeInForce::Fok, TimeInForce::Ioc, TimeInForce::Gtc)] time_in_force: TimeInForce,
) {
    let config = OrderMatchingEngineConfig {
        liquidity_consumption: true,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let (far_side, far_price, near_side) = match order_side {
        OrderSide::Buy => (OrderSide::Buy, "900.00", OrderSide::Sell),
        OrderSide::Sell => (OrderSide::Sell, "1100.00", OrderSide::Buy),
    };

    let far_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            far_side,
            Price::from(far_price),
            Quantity::from("1000.000"),
            100,
        ))
        .build();
    engine_l2.process_order_book_delta(&far_delta).unwrap();

    let near_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            near_side,
            Price::from("1000.00"),
            Quantity::from("50.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&near_delta).unwrap();

    let mut order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .quantity(Quantity::from("50.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine_l2.process_order(&mut order1, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut order2 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .price(Price::from("1000.00"))
        .quantity(Quantity::from("30.000"))
        .time_in_force(time_in_force)
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut order2, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let accepted_count = saved_messages
        .iter()
        .filter(|event| matches!(event, OrderEventAny::Accepted(_)))
        .count();
    let canceled_count = saved_messages
        .iter()
        .filter(|event| matches!(event, OrderEventAny::Canceled(_)))
        .count();
    let filled_count = saved_messages
        .iter()
        .filter(|event| matches!(event, OrderEventAny::Filled(_)))
        .count();

    assert_eq!(accepted_count, 1);
    assert_eq!(filled_count, 0);

    match time_in_force {
        TimeInForce::Fok | TimeInForce::Ioc => {
            assert_eq!(canceled_count, 1);
            assert!(!engine_l2.order_exists(client_order_id));
        }
        TimeInForce::Gtc => {
            assert_eq!(canceled_count, 0);
            assert!(engine_l2.order_exists(client_order_id));
        }
        _ => unreachable!("Unexpected time in force {time_in_force}"),
    }
}

#[rstest]
#[case(OrderSide::Buy)]
#[case(OrderSide::Sell)]
fn test_canceled_fok_order_does_not_consume_liquidity(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] order_side: OrderSide,
    #[values(OrderType::Market, OrderType::Limit)] fok_order_type: OrderType,
) {
    let config = OrderMatchingEngineConfig {
        liquidity_consumption: true,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    // Book has 10 units of liquidity on the side the orders take from
    let (far_side, far_price, near_side) = match order_side {
        OrderSide::Buy => (OrderSide::Buy, "900.00", OrderSide::Sell),
        OrderSide::Sell => (OrderSide::Sell, "1100.00", OrderSide::Buy),
    };
    let far_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            far_side,
            Price::from(far_price),
            Quantity::from("1000.000"),
            100,
        ))
        .build();
    engine_l2.process_order_book_delta(&far_delta).unwrap();

    let near_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            near_side,
            Price::from("1000.00"),
            Quantity::from("10.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&near_delta).unwrap();

    // FOK for more than the available liquidity is canceled without filling
    let mut fok_builder = OrderTestBuilder::new(fok_order_type);
    fok_builder
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .quantity(Quantity::from("15.000"))
        .time_in_force(TimeInForce::Fok)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true);

    if fok_order_type == OrderType::Limit {
        fok_builder.price(Price::from("1000.00"));
    }
    let mut fok_order = fok_builder.build();
    engine_l2.process_order(&mut fok_order, account_id);

    // Without new market data, an IOC can still take the untouched liquidity
    let mut ioc_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .price(Price::from("1000.00"))
        .quantity(Quantity::from("10.000"))
        .time_in_force(TimeInForce::Ioc)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
        .submit(true)
        .build();
    engine_l2.process_order(&mut ioc_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fok_canceled = saved_messages.iter().any(|event| {
        matches!(event, OrderEventAny::Canceled(canceled)
            if canceled.client_order_id == fok_order.client_order_id())
    });
    let filled_events: Vec<_> = saved_messages
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();

    assert!(fok_canceled, "FOK order should be canceled");
    assert_eq!(filled_events.len(), 1);
    assert_eq!(
        filled_events[0].client_order_id,
        ioc_order.client_order_id()
    );
    assert_eq!(filled_events[0].last_qty, Quantity::from("10.000"));
}

#[rstest]
#[case(OrderSide::Buy, AggressorSide::Sell)]
#[case(OrderSide::Sell, AggressorSide::Buy)]
fn test_trade_execution_fill_model_at_limit_with_prob_zero_does_not_fill(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] order_side: OrderSide,
    #[case] aggressor_side: AggressorSide,
) {
    // Test that when trade price equals limit price exactly, the fill model
    // probability check is used. With prob_fill_on_limit=0.0, the order should
    // not fill from trade execution (simulates being at back of queue).

    let fill_model = FillModelAny::Default(DefaultFillModel::new(0.0, 0.0, Some(42)).unwrap());
    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        ..Default::default()
    };

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        fill_model.into(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache.clone(),
        config,
    );

    let mut engine = CachingEngine { engine, cache };

    // Set initial market state
    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1000.00"),
        Price::from("1010.00"),
        Quantity::from("100.000"),
        Quantity::from("100.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);

    // Place limit order at 1005.00 (in the spread)
    let limit_price = Price::from("1005.00");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .price(limit_price)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut limit_order, account_id);
    let accepted = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(accepted.len(), 1);
    assert!(matches!(&accepted[0], OrderEventAny::Accepted(event)
        if event.client_order_id == limit_order.client_order_id()));
    assert!(
        engine
            .get_core()
            .order_exists(limit_order.client_order_id())
    );
    clear_order_event_handler_messages(&order_event_handler);

    // Trade at exactly the limit price
    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        limit_price,
        Quantity::from("10.000"),
        aggressor_side,
        TradeId::new("1"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_trade_tick(&trade);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let filled_count = saved_messages
        .iter()
        .filter(|event| matches!(event, OrderEventAny::Filled(_)))
        .count();

    assert_eq!(
        filled_count, 0,
        "Order should NOT fill when trade at limit price with prob_fill_on_limit=0.0"
    );
}

#[rstest]
#[case(OrderSide::Buy, AggressorSide::Sell)]
#[case(OrderSide::Sell, AggressorSide::Buy)]
fn test_trade_execution_fill_model_at_limit_with_prob_one_fills(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] order_side: OrderSide,
    #[case] aggressor_side: AggressorSide,
) {
    // Test that when trade price equals limit price exactly, with
    // prob_fill_on_limit=1.0 the order fills deterministically.

    let fill_model = FillModelAny::Default(DefaultFillModel::new(1.0, 0.0, Some(42)).unwrap());
    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        ..Default::default()
    };

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        fill_model.into(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache.clone(),
        config,
    );
    let mut engine = CachingEngine { engine, cache };

    // Set initial market state
    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1000.00"),
        Price::from("1010.00"),
        Quantity::from("100.000"),
        Quantity::from("100.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);

    // Place limit order at 1005.00 (in the spread)
    let limit_price = Price::from("1005.00");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .price(limit_price)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut limit_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    // Trade at exactly the limit price
    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        limit_price,
        Quantity::from("10.000"),
        aggressor_side,
        TradeId::new("1"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_trade_tick(&trade);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let filled_events: Vec<_> = saved_messages
        .iter()
        .filter(|event| matches!(event, OrderEventAny::Filled(_)))
        .collect();

    assert_eq!(
        filled_events.len(),
        1,
        "Order should fill when trade at limit price with prob_fill_on_limit=1.0"
    );

    // Verify fill price
    if let OrderEventAny::Filled(filled) = &filled_events[0] {
        assert_eq!(filled.last_px, limit_price);
    }
}

#[rstest]
#[case(OrderSide::Buy, AggressorSide::Sell, "1005.00", "1000.00")]
#[case(OrderSide::Sell, AggressorSide::Buy, "1005.00", "1010.00")]
fn test_trade_execution_crossing_limit_fills_regardless_of_fill_model(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] order_side: OrderSide,
    #[case] aggressor_side: AggressorSide,
    #[case] limit_price_str: &str,
    #[case] trade_price_str: &str,
) {
    // Test that when trade price crosses the limit (better price), the fill
    // model is NOT consulted and the order fills.

    let fill_model = FillModelAny::Default(DefaultFillModel::new(0.0, 0.0, Some(42)).unwrap());
    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        ..Default::default()
    };

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        fill_model.into(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache.clone(),
        config,
    );
    let mut engine = CachingEngine { engine, cache };

    // Set initial market state with wider spread
    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("990.00"),
        Price::from("1020.00"),
        Quantity::from("100.000"),
        Quantity::from("100.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);

    // Place limit order
    let limit_price = Price::from(limit_price_str);
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .price(limit_price)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut limit_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    // Trade crosses the limit price (better price for the order)
    let trade_price = Price::from(trade_price_str);
    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        trade_price,
        Quantity::from("10.000"),
        aggressor_side,
        TradeId::new("1"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_trade_tick(&trade);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let filled_events: Vec<_> = saved_messages
        .iter()
        .filter(|event| matches!(event, OrderEventAny::Filled(_)))
        .collect();

    assert_eq!(
        filled_events.len(),
        1,
        "Order should fill when trade crosses limit regardless of fill model"
    );

    // Verify fill at limit price (conservative)
    if let OrderEventAny::Filled(filled) = &filled_events[0] {
        assert_eq!(filled.last_px, limit_price);
    }
}

// A no-aggressor trade tick overrides both core sides to the trade price;
// `iterate` must not reset the override from the book mid-call. The
// `last_trade_size` gate keeps the override in place so a resting limit at
// the trade price matches in the same iterate.
#[rstest]
fn test_no_aggressor_trade_fills_resting_limit_at_trade_price(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    // Wide spread: bid 95, ask 105
    let bid_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("95.00"),
            Quantity::from("10.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&bid_delta).unwrap();
    let ask_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("105.00"),
            Quantity::from("10.000"),
            2,
        ))
        .build();
    engine_l2.process_order_book_delta(&ask_delta).unwrap();

    // Resting BUY at 100 sits in core (Maker), inside the spread
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("100.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut limit, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    // No-aggressor trade at 100. process_trade_tick overrides both core sides
    // to 100 before calling iterate; the gate must hold that override.
    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Quantity::from("1.000"),
        AggressorSide::NoAggressor,
        TradeId::new("1"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine_l2.process_trade_tick(&trade);

    let fills: Vec<_> = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        fills.len(),
        1,
        "no-aggressor trade at the limit price must fill the resting BUY",
    );
    assert_eq!(fills[0].client_order_id, client_order_id);
}

#[rstest]
#[case(OrderSide::Buy, AggressorSide::Sell)]
#[case(OrderSide::Sell, AggressorSide::Buy)]
fn test_trade_execution_fill_model_rejection_still_applies_liquidity_consumption(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] order_side: OrderSide,
    #[case] aggressor_side: AggressorSide,
) {
    // Test that when trade execution fill is skipped due to fill model rejection,
    // liquidity consumption tracking from the trade is still applied.
    //
    // Setup: No book liquidity at the limit/trade price, so trade execution path
    // is exercised. Fill model rejects (prob=0), verifying the skip-trade-fill branch.

    let fill_model = FillModelAny::Default(DefaultFillModel::new(0.0, 0.0, Some(42)).unwrap());
    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        liquidity_consumption: true,
        ..Default::default()
    };

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        fill_model.into(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache.clone(),
        config,
    );
    let mut engine = CachingEngine { engine, cache };

    // Set up book with liquidity AWAY from the limit/trade price (1010.00).
    // This ensures fills_at_trade_price=False so trade execution path is exercised.
    if order_side == OrderSide::Buy {
        let bid_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Buy,
                Price::from("900.00"),
                Quantity::from("1000.000"),
                100,
            ))
            .build();
        engine.process_order_book_delta(&bid_delta).unwrap();

        // Ask at 1005.00 - NOT at 1010.00 where limit/trade will be
        let ask_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Sell,
                Price::from("1005.00"),
                Quantity::from("50.000"),
                1,
            ))
            .build();
        engine.process_order_book_delta(&ask_delta).unwrap();
    } else {
        let ask_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Sell,
                Price::from("1100.00"),
                Quantity::from("1000.000"),
                100,
            ))
            .build();
        engine.process_order_book_delta(&ask_delta).unwrap();

        // Bid at 1015.00 - NOT at 1010.00 where limit/trade will be
        let bid_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Buy,
                Price::from("1015.00"),
                Quantity::from("50.000"),
                1,
            ))
            .build();
        engine.process_order_book_delta(&bid_delta).unwrap();
    }

    // First order consumes book liquidity (at 1005.00 or 1015.00)
    let mut order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .quantity(Quantity::from("50.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut order1, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let filled_count = saved_messages
        .iter()
        .filter(|event| matches!(event, OrderEventAny::Filled(_)))
        .count();
    assert_eq!(filled_count, 1);
    clear_order_event_handler_messages(&order_event_handler);

    // Place limit order at 1010.00 (in the spread, no book liquidity here)
    let limit_price = Price::from("1010.00");
    let mut order2 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .price(limit_price)
        .quantity(Quantity::from("30.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
        .submit(true)
        .build();
    engine.process_order(&mut order2, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    // Trade tick at the limit price.
    // fills_at_trade_price=False (no book at 1010.00) → trade execution path entered
    // Fill model rejects (prob=0) → no fill
    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        limit_price,
        Quantity::from("100.000"),
        aggressor_side,
        TradeId::new("1"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_trade_tick(&trade);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let filled_count = saved_messages
        .iter()
        .filter(|event| matches!(event, OrderEventAny::Filled(_)))
        .count();

    assert_eq!(
        filled_count, 0,
        "Order should NOT fill when fill model rejects at limit price"
    );
}

#[rstest]
fn test_bar_execution_fills_stop_order(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, Some(config));

    // Set initial market with a quote tick so bid/ask are initialized
    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1499.00"),
        Price::from("1501.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::from(1_u64),
        UnixNanos::from(1_u64),
    );
    engine.process_quote_tick(&quote);

    // Place SELL stop at 1490 (not triggered: bid=1499 > 1490)
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut stop_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::from("1490.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut stop_order, account_id);

    clear_order_event_handler_messages(&order_event_handler);

    // Process a bar that sweeps through the stop trigger via the low tick
    let bar_type = BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL");
    let bar = Bar {
        bar_type,
        open: Price::from("1500.00"),
        high: Price::from("1510.00"),
        low: Price::from("1480.00"),
        close: Price::from("1495.00"),
        volume: Quantity::from("100.000"),
        ts_event: UnixNanos::from(2_u64),
        ts_init: UnixNanos::from(2_u64),
    };
    engine.process_bar(&bar);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fill = saved_messages
        .iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .expect("Expected stop order to fill during bar execution");

    // Fill should be at trigger price (L1 stop market fills at trigger, not book price)
    assert_eq!(fill.client_order_id, client_order_id);
    assert_eq!(fill.last_px, Price::from("1490.00"));
}

#[rstest]
fn test_bar_execution_triggers_last_price_stop_on_its_leg(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };

    let mut engine =
        get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, Some(config));
    let bar_type = BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL");

    let flat_bar = Bar {
        bar_type,
        open: Price::from("1500.00"),
        high: Price::from("1500.00"),
        low: Price::from("1500.00"),
        close: Price::from("1500.00"),
        volume: Quantity::from("100.000"),
        ts_event: UnixNanos::from(1_u64),
        ts_init: UnixNanos::from(1_u64),
    };

    engine.process_bar(&flat_bar);

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut stop_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::from("1490.00"))
        .trigger_type(TriggerType::LastPrice)
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut stop_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    // Only the low leg moves through the trigger
    let falling_bar = Bar {
        bar_type,
        open: Price::from("1500.00"),
        high: Price::from("1500.00"),
        low: Price::from("1480.00"),
        close: Price::from("1480.00"),
        volume: Quantity::from("100.000"),
        ts_event: UnixNanos::from(2_u64),
        ts_init: UnixNanos::from(2_u64),
    };

    engine.process_bar(&falling_bar);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);

    let fill = saved_messages
        .iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .expect("Expected stop order to fill on the low leg");

    assert_eq!(fill.client_order_id, client_order_id);
    assert_eq!(fill.last_px, Price::from("1490.00"));
    assert_eq!(engine.get_core().last, Some(Price::from("1480.00")));
}

#[rstest]
fn test_bar_adaptive_ordering_fills_low_side_first(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        bar_adaptive_high_low_ordering: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, Some(config));

    // Set initial market
    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1500.00"),
        Price::from("1500.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::from(1_u64),
        UnixNanos::from(1_u64),
    );
    engine.process_quote_tick(&quote);

    // Place BUY stop at 1510 and SELL stop at 1490 (both not triggered)
    let buy_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut buy_stop = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1510.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(buy_id)
        .submit(true)
        .build();
    engine.process_order(&mut buy_stop, account_id);

    let sell_id = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut sell_stop = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::from("1490.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(sell_id)
        .submit(true)
        .build();
    engine.process_order(&mut sell_stop, account_id);

    clear_order_event_handler_messages(&order_event_handler);

    // Bar with open closer to low: |H-O|=22 > |L-O|=18 → adaptive → L processed first
    let bar_type = BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL");
    let bar = Bar {
        bar_type,
        open: Price::from("1498.00"),
        high: Price::from("1520.00"),
        low: Price::from("1480.00"),
        close: Price::from("1500.00"),
        volume: Quantity::from("100.000"),
        ts_event: UnixNanos::from(2_u64),
        ts_init: UnixNanos::from(2_u64),
    };
    engine.process_bar(&bar);

    // With adaptive ordering, low is processed before high.
    // SELL stop triggers on low tick, BUY stop triggers on high tick.
    // Verify SELL fill comes before BUY fill.
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fills: Vec<&OrderFilled> = saved_messages
        .iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 2, "Both stops should fill");
    assert_eq!(
        fills[0].client_order_id, sell_id,
        "SELL should fill first (low processed before high)"
    );
    assert_eq!(fills[1].client_order_id, buy_id, "BUY should fill second");
}

#[rstest]
fn test_quote_bar_adaptive_ordering_fills_low_side_first(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        bar_adaptive_high_low_ordering: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, Some(config));

    // Set initial market
    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1500.00"),
        Price::from("1500.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::from(1_u64),
        UnixNanos::from(1_u64),
    );
    engine.process_quote_tick(&quote);

    let buy_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut buy_stop = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1510.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(buy_id)
        .submit(true)
        .build();
    engine.process_order(&mut buy_stop, account_id);

    let sell_id = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut sell_stop = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::from("1490.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(sell_id)
        .submit(true)
        .build();
    engine.process_order(&mut sell_stop, account_id);

    clear_order_event_handler_messages(&order_event_handler);

    // BID/ASK bar pair with open closer to low: |H-O|=22 > |L-O|=18 -> L processed first
    let bid_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-BID-EXTERNAL"),
        open: Price::from("1498.00"),
        high: Price::from("1520.00"),
        low: Price::from("1480.00"),
        close: Price::from("1500.00"),
        volume: Quantity::from("100.000"),
        ts_event: UnixNanos::from(2_u64),
        ts_init: UnixNanos::from(2_u64),
    };
    let ask_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-ASK-EXTERNAL"),
        open: Price::from("1498.00"),
        high: Price::from("1520.00"),
        low: Price::from("1480.00"),
        close: Price::from("1500.00"),
        volume: Quantity::from("100.000"),
        ts_event: UnixNanos::from(2_u64),
        ts_init: UnixNanos::from(2_u64),
    };
    engine.process_bar(&bid_bar);
    engine.process_bar(&ask_bar);

    // With adaptive ordering the low leg processes before the high leg, so the
    // SELL stop (triggered on the low) fills before the BUY stop (v1 parity)
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fills: Vec<&OrderFilled> = saved_messages
        .iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 2, "Both stops should fill");
    assert_eq!(
        fills[0].client_order_id, sell_id,
        "SELL should fill first (low processed before high)"
    );
    assert_eq!(fills[1].client_order_id, buy_id, "BUY should fill second");
}

#[rstest]
fn test_reset_clears_cached_quote_bars(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
) {
    let _ = order_event_handler;
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };
    let mut engine = get_order_matching_engine(instrument_eth_usdt, None, None, None, Some(config));

    // Cache one side of a quote-bar pair, then reset
    let bid_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-BID-EXTERNAL"),
        open: Price::from("1498.00"),
        high: Price::from("1520.00"),
        low: Price::from("1480.00"),
        close: Price::from("1500.00"),
        volume: Quantity::from("100.000"),
        ts_event: UnixNanos::from(2_u64),
        ts_init: UnixNanos::from(2_u64),
    };
    engine.process_bar(&bid_bar);
    engine.reset();

    // The opposite side arriving with the same timestamp must not pair with the
    // stale pre-reset bid bar
    let ask_bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-ASK-EXTERNAL"),
        open: Price::from("1499.00"),
        high: Price::from("1521.00"),
        low: Price::from("1481.00"),
        close: Price::from("1501.00"),
        volume: Quantity::from("100.000"),
        ts_event: UnixNanos::from(2_u64),
        ts_init: UnixNanos::from(2_u64),
    };
    engine.process_bar(&ask_bar);

    assert_eq!(engine.best_bid_price(), None);
}

#[rstest]
fn test_trade_tick_without_trade_execution_maintains_trailing_stop_without_filling_limit(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        trade_execution: false,
        ..Default::default()
    };
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache),
        None,
        Some(config),
    );

    let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("10.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&delta).unwrap();

    let limit_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1480.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(limit_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut limit_order, account_id);

    let trailing_stop_id = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut trailing_stop = OrderTestBuilder::new(OrderType::TrailingStopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::from("1510.00"))
        .trigger_type(TriggerType::LastPrice)
        .trailing_offset(dec!(5))
        .trailing_offset_type(TrailingOffsetType::Price)
        .client_order_id(trailing_stop_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut trailing_stop, account_id);

    let bid_ask_stop_id = ClientOrderId::from("O-19700101-000000-001-001-3");
    let mut bid_ask_stop = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::from("1480.00"))
        .trigger_type(TriggerType::BidAsk)
        .quantity(Quantity::from("1.000"))
        .client_order_id(bid_ask_stop_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut bid_ask_stop, account_id);

    engine_l2.process_status(MarketStatusAction::Pause);
    let triggering_bid = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("1460.00"),
            Quantity::from("10.000"),
            3,
        ))
        .build();
    engine_l2.process_order_book_delta(&triggering_bid).unwrap();
    let crossing_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1470.00"),
            Quantity::from("10.000"),
            2,
        ))
        .build();
    engine_l2.process_order_book_delta(&crossing_delta).unwrap();
    engine_l2.process_status(MarketStatusAction::Trading);
    clear_order_event_handler_messages(&order_event_handler);

    let favorable_trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1480.00"),
        Quantity::from("1.000"),
        AggressorSide::Sell,
        TradeId::new("1"),
        UnixNanos::from(1_u64),
        UnixNanos::from(1_u64),
    );
    engine_l2.process_trade_tick(&favorable_trade);

    let favorable_trade_events = get_order_event_handler_messages(&order_event_handler);
    let updated = favorable_trade_events
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Updated(updated) => Some(updated),
            _ => None,
        })
        .expect("Expected favorable trade to update trailing stop");

    assert_eq!(favorable_trade_events.len(), 1);
    assert_eq!(updated.client_order_id, trailing_stop_id);
    assert_eq!(updated.trigger_price, Some(Price::from("1485.00")));
    assert!(engine_l2.order_exists(limit_order_id));
    assert!(engine_l2.order_exists(trailing_stop_id));
    assert!(engine_l2.order_exists(bid_ask_stop_id));
    assert_eq!(
        engine_l2
            .get_core()
            .get_order(trailing_stop_id)
            .and_then(|order| order.trigger_price),
        Some(Price::from("1485.00")),
    );

    clear_order_event_handler_messages(&order_event_handler);

    let triggering_trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1490.00"),
        Quantity::from("1.000"),
        AggressorSide::Buy,
        TradeId::new("2"),
        UnixNanos::from(2_u64),
        UnixNanos::from(2_u64),
    );
    engine_l2.process_trade_tick(&triggering_trade);

    let triggering_trade_events = get_order_event_handler_messages(&order_event_handler);
    let fill = triggering_trade_events
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .expect("Expected triggering trade to fill trailing stop from book liquidity");

    assert_eq!(triggering_trade_events.len(), 1);
    assert_eq!(fill.client_order_id, trailing_stop_id);
    assert_eq!(fill.last_px, Price::from("1470.00"));
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
    assert!(engine_l2.order_exists(limit_order_id));
    assert!(!engine_l2.order_exists(trailing_stop_id));
    assert!(engine_l2.order_exists(bid_ask_stop_id));
}

#[rstest]
fn test_gtd_order_partially_filled_then_expired(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        support_gtd_orders: true,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    // Add partial sell-side liquidity (0.500 available but order wants 1.000)
    let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("0.500"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&delta).unwrap();

    // Submit GTD limit buy at 1500 for 1.000 - will partially fill 0.500
    let expire_ns: u64 = 1_500_000_000_000_000_000;
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .time_in_force(TimeInForce::Gtd)
        .expire_time(UnixNanos::from(expire_ns))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut limit_order, account_id);

    // Verify partial fill
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fill_count = saved_messages
        .iter()
        .filter(|e| matches!(e, OrderEventAny::Filled(_)))
        .count();
    assert_eq!(fill_count, 1, "Should have 1 partial fill");

    let fill = saved_messages
        .iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .unwrap();
    assert_eq!(fill.last_qty, Quantity::from("0.500"));

    clear_order_event_handler_messages(&order_event_handler);

    // The engine doesn't deplete book liquidity on fills, so explicitly
    // remove the consumed ask level before driving the boundary tick.
    // Without this, the matching pass would re-fill the resting buy.
    let delete_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Delete)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("0.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&delete_delta).unwrap();

    clear_order_event_handler_messages(&order_event_handler);

    // Drive iterate past expire_time. With no matching liquidity, the
    // resting buy cannot fill and GTD expiry fires.
    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1490.00"),
        Price::from("1510.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::from(expire_ns + 1),
        UnixNanos::from(expire_ns + 1),
    );
    engine_l2.process_quote_tick(&quote);

    // Remaining quantity should expire
    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let expired = saved_messages
        .iter()
        .find_map(|e| match e {
            OrderEventAny::Expired(exp) => Some(exp),
            _ => None,
        })
        .expect("Expected OrderExpired event for GTD order");
    assert_eq!(expired.client_order_id, client_order_id);
}

#[rstest]
fn test_gtd_order_at_boundary_tick_fills_before_expiry(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    // A GTD order whose expire_time matches the tick that would fill it
    // should fill, not expire. Matching runs before GTD-expire in iterate.
    let config = OrderMatchingEngineConfig {
        support_gtd_orders: true,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let initial_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1505.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&initial_delta).unwrap();

    let expire_ns: u64 = 1_500_000_000_000_000_000;
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .time_in_force(TimeInForce::Gtd)
        .expire_time(UnixNanos::from(expire_ns))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut limit_order, account_id);

    clear_order_event_handler_messages(&order_event_handler);

    // Cross the spread at the exact expire timestamp: ask drops to 1500
    let crossing_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            2,
        ))
        .ts_init(UnixNanos::from(expire_ns))
        .build();
    engine_l2.process_order_book_delta(&crossing_delta).unwrap();

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fill = saved_messages
        .iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .expect("Expected OrderFilled event at boundary tick");
    assert_eq!(fill.client_order_id, client_order_id);
    assert_eq!(fill.last_qty, Quantity::from("1.000"));

    let expired_count = saved_messages
        .iter()
        .filter(|e| matches!(e, OrderEventAny::Expired(_)))
        .count();
    assert_eq!(expired_count, 0, "Order should not expire after filling");
}

#[rstest]
#[case::before(-1, true, false)]
#[case::boundary(0, true, false)]
#[case::after(1, true, true)]
#[case::disabled(1, false, false)]
fn test_gtd_limit_crossing_tick(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(false, true)] partial: bool,
    #[case] expiry_offset: i64,
    #[case] support_gtd_orders: bool,
    #[case] expires: bool,
) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(cache.clone());

    let config = OrderMatchingEngineConfig {
        support_gtd_orders,
        ..Default::default()
    };

    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        Some(clock.clone()),
        Some(cache.clone()),
        None,
        Some(config),
    );
    let expiry = 1_500_000_000_000_000_000_u64;

    let initial_price = if partial {
        "1500.00"
    } else if side == OrderSide::Buy {
        "1505.00"
    } else {
        "1495.00"
    };

    let initial = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_order(BookOrder::new(
            side.opposite(),
            Price::from(initial_price),
            Quantity::from("0.400"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&initial).unwrap();

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .time_in_force(TimeInForce::Gtd)
        .expire_time(UnixNanos::from(expiry))
        .submit(true)
        .build();
    let id = order.client_order_id();
    engine.process_order(&mut order, account_id);

    let initial_filled_qty = if partial { "0.400" } else { "0.000" };
    assert_eq!(
        cache.borrow().order(&id).unwrap().filled_qty(),
        Quantity::from(initial_filled_qty)
    );
    clear_order_event_handler_messages(&handler);

    let timestamp = UnixNanos::from(expiry.checked_add_signed(expiry_offset).unwrap());
    clock.borrow_mut().set_time(timestamp);
    let crossing = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_order(BookOrder::new(
            side.opposite(),
            Price::from("1500.00"),
            Quantity::from("1.000"),
            2,
        ))
        .ts_init(timestamp)
        .build();
    engine.process_order_book_delta(&crossing).unwrap();

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].client_order_id(), id);

    let expected_status = if expires {
        OrderStatus::Expired
    } else {
        OrderStatus::Filled
    };

    let expected_filled_qty = if expires { initial_filled_qty } else { "1.000" };
    let cache = cache.borrow();
    let cached = cache.order(&id).unwrap();
    assert_eq!(cached.status(), expected_status);
    assert_eq!(cached.filled_qty(), Quantity::from(expected_filled_qty));

    if expires {
        assert!(matches!(&events[0], OrderEventAny::Expired(event) if event.ts_event == timestamp));
    } else {
        let OrderEventAny::Filled(fill) = &events[0] else {
            panic!("Expected fill, found {:?}", events[0]);
        };

        assert_eq!(
            fill.last_qty,
            Quantity::from(if partial { "0.600" } else { "1.000" })
        );
        assert_eq!(fill.last_px, Price::from("1500.00"));
        assert_eq!(fill.order_side, side);
    }

    assert!(!engine.order_exists(id));
    assert!(engine.get_open_orders().is_empty());
}

#[rstest]
fn test_gtd_stop_crossing_tick_after_expiry(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(TriggerType::BidAsk, TriggerType::MarkPrice)] trigger_type: TriggerType,
    #[values(false, true)] support_gtd_orders: bool,
) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(cache.clone());

    let config = OrderMatchingEngineConfig {
        support_gtd_orders,
        ..Default::default()
    };

    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        Some(clock.clone()),
        Some(cache.clone()),
        None,
        Some(config),
    );

    let initial = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1499.00"),
        Price::from("1501.00"),
        Quantity::from("2.000"),
        Quantity::from("3.000"),
        0.into(),
        0.into(),
    );
    engine.process_quote_tick(&initial);

    let trigger_price = Price::from(if side == OrderSide::Buy {
        "1510.00"
    } else {
        "1490.00"
    });

    let expiry = UnixNanos::from(1_500_000_000_000_000_000_u64);
    let mut order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .quantity(Quantity::from("1.000"))
        .trigger_price(trigger_price)
        .trigger_type(trigger_type)
        .time_in_force(TimeInForce::Gtd)
        .expire_time(expiry)
        .submit(true)
        .build();
    let id = order.client_order_id();
    engine.process_order(&mut order, account_id);
    assert!(engine.order_exists(id));
    clear_order_event_handler_messages(&handler);

    let timestamp = UnixNanos::from(expiry.as_u64() + 1);
    clock.borrow_mut().set_time(timestamp);

    if trigger_type == TriggerType::MarkPrice {
        let mark = MarkPriceUpdate::new(
            instrument_eth_usdt.id(),
            trigger_price,
            timestamp,
            timestamp,
        );
        engine.process_mark_price(&mark);
    } else {
        let crossing = QuoteTick::new(
            instrument_eth_usdt.id(),
            trigger_price,
            trigger_price,
            Quantity::from("2.000"),
            Quantity::from("3.000"),
            timestamp,
            timestamp,
        );
        engine.process_quote_tick(&crossing);
    }

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(events.len(), 1, "{events:?}");

    let (expected_status, expected_filled_qty) = match (&events[0], support_gtd_orders) {
        (OrderEventAny::Expired(event), true) => {
            assert_eq!(event.client_order_id, id);
            assert_eq!(event.ts_event, timestamp);
            (OrderStatus::Expired, Quantity::from("0.000"))
        }
        (OrderEventAny::Filled(fill), false) => {
            let expected_price = match (trigger_type, side) {
                (TriggerType::MarkPrice, OrderSide::Buy) => initial.ask_price,
                (TriggerType::MarkPrice, OrderSide::Sell) => initial.bid_price,
                _ => trigger_price,
            };

            assert_eq!(fill.client_order_id, id);
            assert_eq!(fill.order_side, side);
            assert_eq!(fill.last_qty, Quantity::from("1.000"));
            assert_eq!(fill.last_px, expected_price);
            (OrderStatus::Filled, Quantity::from("1.000"))
        }
        _ => panic!("Unexpected GTD stop event: {:?}", events[0]),
    };

    let cache = cache.borrow();
    let cached = cache.order(&id).unwrap();
    assert_eq!(cached.status(), expected_status);
    assert_eq!(cached.filled_qty(), expected_filled_qty);
    assert!(!engine.order_exists(id));
    assert!(engine.get_open_orders().is_empty());
}

#[rstest]
fn test_gtd_expiry_cancels_crossing_contingent_order(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(ContingencyType::Oco, ContingencyType::Ouo)] contingency_type: ContingencyType,
    #[values(false, true)] sibling_gtd: bool,
    #[values(false, true)] support_gtd_orders: bool,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(cache.clone());

    let config = OrderMatchingEngineConfig {
        support_gtd_orders,
        ..Default::default()
    };

    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        Some(config),
    );
    let expiry = UnixNanos::from(1_500_000_000_000_000_000_u64);
    let id = ClientOrderId::from("GTD");
    let sibling_id = ClientOrderId::from("LINKED");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .client_order_id(id)
        .side(side)
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .time_in_force(TimeInForce::Gtd)
        .expire_time(expiry)
        .contingency_type(contingency_type)
        .linked_order_ids(vec![sibling_id])
        .submit(true)
        .build();
    let mut sibling_builder = OrderTestBuilder::new(OrderType::Limit);
    sibling_builder
        .instrument_id(instrument_eth_usdt.id())
        .client_order_id(sibling_id)
        .side(side.opposite())
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .contingency_type(contingency_type)
        .linked_order_ids(vec![id])
        .submit(true);

    if sibling_gtd {
        sibling_builder
            .time_in_force(TimeInForce::Gtd)
            .expire_time(expiry);
    }

    let mut sibling = sibling_builder.build();
    cache_order(&cache, &order);
    cache_order(&cache, &sibling);
    engine.process_order(&mut order, account_id);
    engine.process_order(&mut sibling, account_id);
    assert_eq!(engine.get_open_orders().len(), 2);
    clear_order_event_handler_messages(&handler);

    let timestamp = UnixNanos::from(expiry.as_u64() + 1);

    let crossing = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1500.00"),
        Price::from("1500.00"),
        Quantity::from("2.000"),
        Quantity::from("3.000"),
        timestamp,
        timestamp,
    );
    engine.process_quote_tick(&crossing);

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(events.len(), 2, "{events:?}");

    let (canceled_id, terminal_id) = if support_gtd_orders || side == OrderSide::Buy {
        (sibling_id, id)
    } else {
        (id, sibling_id)
    };

    let (terminal_type, terminal_status, terminal_filled_qty) = if support_gtd_orders {
        (
            OrderEventType::Expired,
            OrderStatus::Expired,
            Quantity::from("0.000"),
        )
    } else {
        (
            OrderEventType::Filled,
            OrderStatus::Filled,
            Quantity::from("1.000"),
        )
    };

    let summary: Vec<_> = events
        .iter()
        .map(|event| (event.client_order_id(), event.event_type()))
        .collect();
    let mut expected = vec![
        (canceled_id, OrderEventType::Canceled),
        (terminal_id, terminal_type),
    ];

    if !support_gtd_orders {
        expected.reverse();
    }

    assert_eq!(summary, expected);

    if let OrderEventAny::Filled(fill) = &events[usize::from(support_gtd_orders)] {
        assert_eq!(fill.last_qty, Quantity::from("1.000"));
        assert_eq!(fill.last_px, Price::from("1500.00"));
        assert_eq!(fill.order_side, OrderSide::Buy);
    }

    let cache = cache.borrow();
    for (order_id, status, filled_qty) in [
        (canceled_id, OrderStatus::Canceled, Quantity::from("0.000")),
        (terminal_id, terminal_status, terminal_filled_qty),
    ] {
        let cached = cache.order(&order_id).unwrap();
        assert_eq!(cached.status(), status);
        assert_eq!(cached.filled_qty(), filled_qty);
    }

    assert!(!engine.order_exists(id));
    assert!(!engine.order_exists(sibling_id));
    assert!(engine.get_open_orders().is_empty());
}

#[rstest]
#[case::boundary(0, (OrderStatus::Filled, "1.000"), (OrderStatus::Accepted, "0.000"))]
#[case::after(1, (OrderStatus::Expired, "0.000"), (OrderStatus::Filled, "1.000"))]
fn test_gtd_expiry_preserves_trade_queue_volume(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[case] expiry_offset: u64,
    #[case] expected_order: (OrderStatus, &str),
    #[case] expected_eligible: (OrderStatus, &str),
) {
    let (mut engine, cache, handler) = get_l1_queue_position_engine(instrument_eth_usdt.clone());

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1499.00"),
        Price::from("1501.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        0.into(),
        0.into(),
    );
    engine.process_quote_tick(&quote);

    let price = Price::from(if side == OrderSide::Buy {
        "1499.00"
    } else {
        "1501.00"
    });

    let expiry = 100_u64;
    let id = ClientOrderId::from("GTD");
    let eligible_id = ClientOrderId::from("ELIGIBLE");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .client_order_id(id)
        .side(side)
        .price(price)
        .quantity(Quantity::from("1.000"))
        .time_in_force(TimeInForce::Gtd)
        .expire_time(UnixNanos::from(expiry))
        .submit(true)
        .build();
    let mut eligible = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .client_order_id(eligible_id)
        .side(side)
        .price(price)
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    engine.process_order(&mut eligible, account_id);
    assert_eq!(engine.get_open_orders().len(), 2);
    clear_order_event_handler_messages(&handler);
    let timestamp = UnixNanos::from(expiry + expiry_offset);

    let aggressor = if side == OrderSide::Buy {
        AggressorSide::Sell
    } else {
        AggressorSide::Buy
    };

    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        price,
        Quantity::from("2.000"),
        aggressor,
        TradeId::from("QUEUE"),
        timestamp,
        timestamp,
    );
    engine.process_trade_tick(&trade);

    let (expected_status, expected_filled_qty) = expected_order;
    let (expected_eligible_status, expected_eligible_filled_qty) = expected_eligible;
    let expires = expected_status == OrderStatus::Expired;
    let events = get_order_event_handler_messages(&handler);
    assert_eq!(events.len(), if expires { 2 } else { 1 }, "{events:?}");

    if expires {
        assert!(matches!(&events[0], OrderEventAny::Expired(event) if event.client_order_id == id));
    }

    let OrderEventAny::Filled(fill) = events.last().unwrap() else {
        panic!("Expected fill, found {events:?}");
    };

    assert_eq!(fill.client_order_id, if expires { eligible_id } else { id });
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
    assert_eq!(fill.last_px, price);
    assert_eq!(fill.order_side, side);
    let cache = cache.borrow();
    assert_eq!(cache.order(&id).unwrap().status(), expected_status);
    assert_eq!(
        cache.order(&id).unwrap().filled_qty(),
        Quantity::from(expected_filled_qty)
    );
    assert_eq!(
        cache.order(&eligible_id).unwrap().status(),
        expected_eligible_status
    );
    assert_eq!(
        cache.order(&eligible_id).unwrap().filled_qty(),
        Quantity::from(expected_eligible_filled_qty)
    );
    assert!(!engine.order_exists(id));
    assert_eq!(engine.order_exists(eligible_id), !expires);
}

#[rstest]
#[case::boundary(0, OrderStatus::Filled)]
#[case::after(1, OrderStatus::Expired)]
fn test_gtd_order_at_bar_timestamp(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[case] expiry_offset: u64,
    #[case] expected_status: OrderStatus,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1495.00"),
        Price::from("1505.00"),
        Quantity::from("2.000"),
        Quantity::from("3.000"),
        0.into(),
        0.into(),
    );
    engine.process_quote_tick(&quote);
    let expiry = 1_500_000_000_000_000_000_u64;
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("1.000"))
        .time_in_force(TimeInForce::Gtd)
        .expire_time(UnixNanos::from(expiry))
        .submit(true)
        .build();
    let id = order.client_order_id();
    engine.process_order(&mut order, account_id);
    assert!(engine.order_exists(id));
    clear_order_event_handler_messages(&handler);
    let timestamp = UnixNanos::from(expiry + expiry_offset);

    let bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL"),
        open: Price::from("1500.00"),
        high: Price::from("1510.00"),
        low: Price::from("1490.00"),
        close: Price::from("1505.00"),
        volume: Quantity::from("4.000"),
        ts_event: UnixNanos::from(expiry - 1_000_000_000),
        ts_init: timestamp,
    };

    engine.process_bar(&bar);

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].client_order_id(), id);

    let expected_filled_qty = match expected_status {
        OrderStatus::Filled => {
            let OrderEventAny::Filled(fill) = &events[0] else {
                panic!("Expected bar fill, found {events:?}");
            };

            assert_eq!(fill.last_qty, Quantity::from("1.000"));
            assert_eq!(fill.last_px, bar.open);
            assert_eq!(fill.order_side, side);
            Quantity::from("1.000")
        }
        OrderStatus::Expired => {
            assert_eq!(events[0].event_type(), OrderEventType::Expired);
            Quantity::from("0.000")
        }
        _ => panic!("Unexpected expected order status: {expected_status:?}"),
    };

    let cache = cache.borrow();
    let cached = cache.order(&id).unwrap();
    assert_eq!(cached.status(), expected_status);
    assert_eq!(cached.filled_qty(), expected_filled_qty);
    assert!(!engine.order_exists(id));
    assert!(engine.get_open_orders().is_empty());
}

#[rstest]
fn test_price_protection_exact_boundary_fills(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    // Protection of 100 points on ETHUSDT (price_increment=0.01) means
    // max BUY price = ask + 100 * 0.01 = ask + 1.00
    let config = OrderMatchingEngineConfig::builder()
        .price_protection_points(100_u32)
        .build();

    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    // Add two ask levels: one at boundary, one beyond
    let delta1 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    // 1500 + 100*0.01 = 1501.00 is the boundary
    let delta2 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1501.00"),
            Quantity::from("1.000"),
            2,
        ))
        .build();
    engine_l2.process_order_book_delta(&delta1).unwrap();
    engine_l2.process_order_book_delta(&delta2).unwrap();

    // Market BUY for 2.000 - should fill both levels (1500 + 1501 are both <= 1501 boundary)
    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut market_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fills: Vec<&OrderFilled> = saved_messages
        .iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 2, "Both levels at/within boundary should fill");
    assert_eq!(fills[0].last_px, Price::from("1500.00"));
    assert_eq!(fills[1].last_px, Price::from("1501.00"));
}

#[rstest]
fn test_trade_tick_seeds_liquidity_consumption_for_stop_market_fill(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // Scenario from issue #3596: a BUY trade consumes ask-side liquidity,
    // then a resting stop market BUY order triggers. The stop order should
    // fill against post-trade liquidity (reduced book), not the full pre-trade book.
    //
    // Book asks: 1000.00×10, 1001.00×10
    // Stop BUY trigger=1001.00 (above best ask, won't trigger on submission)
    // Trade: BUY 8 @ 1001.00 (consumes 8 from best ask at 1000.00, triggers stop)
    // Stop BUY qty=5 fills → should get 2 @ 1000.00 + 3 @ 1001.00
    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        liquidity_consumption: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let bid_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("900.00"),
            Quantity::from("100.000"),
            100,
        ))
        .build();
    engine.process_order_book_delta(&bid_delta).unwrap();

    let ask1 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1000.00"),
            Quantity::from("10.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&ask1).unwrap();

    let ask2 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1001.00"),
            Quantity::from("10.000"),
            2,
        ))
        .build();
    engine.process_order_book_delta(&ask2).unwrap();

    // Trigger at 1001.00, above current best ask of 1000.00, so not triggered on submission
    let mut stop_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1001.00"))
        .quantity(Quantity::from("5.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut stop_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    // BUY trade at 1001.00 size=8 triggers the stop and consumes 8 from best ask.
    // ts_event=2 > book.ts_last=1, so seeding proceeds (trade is newer than book).
    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1001.00"),
        Quantity::from("8.000"),
        AggressorSide::Buy,
        TradeId::new("1"),
        UnixNanos::from(2_u64),
        UnixNanos::from(2_u64),
    );
    engine.process_trade_tick(&trade);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fills: Vec<_> = saved_messages
        .iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();

    let actual: Vec<_> = fills
        .iter()
        .map(|fill| (fill.client_order_id, fill.last_px, fill.last_qty))
        .collect();
    assert_eq!(
        actual,
        vec![
            (
                stop_order.client_order_id(),
                Price::from("1000.00"),
                Quantity::from("2.000")
            ),
            (
                stop_order.client_order_id(),
                Price::from("1001.00"),
                Quantity::from("3.000")
            ),
        ]
    );
}

#[rstest]
fn test_trade_tick_seeds_consumption_with_stale_entry_reconciles(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // Verifies that seed_trade_consumption reconciles stale consumption entries.
    // If the book level size changed since the last consumption entry was created,
    // the seeded consumption must update original_size to prevent
    // apply_liquidity_consumption from resetting consumed to 0.
    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        liquidity_consumption: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let bid_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("900.00"),
            Quantity::from("100.000"),
            100,
        ))
        .build();
    engine.process_order_book_delta(&bid_delta).unwrap();

    let ask1 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1000.00"),
            Quantity::from("10.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&ask1).unwrap();

    let ask2 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1001.00"),
            Quantity::from("20.000"),
            2,
        ))
        .build();
    engine.process_order_book_delta(&ask2).unwrap();

    // Fill a market BUY to populate consumption at 1000.00 with original_size=10
    let mut order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("3.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut order1, account_id);

    // Update ask level to a new size (simulating fresh book data)
    let ask_update = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Update)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1000.00"),
            Quantity::from("8.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&ask_update).unwrap();

    // Consumption entry for 1000.00 now has original_size=10 but book shows 8 (stale).
    // Stop trigger at 1001.00 (above best ask 1000.00, won't trigger on submission).
    let mut stop_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1001.00"))
        .quantity(Quantity::from("5.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
        .submit(true)
        .build();
    engine.process_order(&mut stop_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    // Trade consumes 6 of 8 at 1000.00 and triggers the stop
    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1001.00"),
        Quantity::from("6.000"),
        AggressorSide::Buy,
        TradeId::new("1"),
        UnixNanos::from(2_u64),
        UnixNanos::from(2_u64),
    );
    engine.process_trade_tick(&trade);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fills: Vec<_> = saved_messages
        .iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();

    assert!(
        !fills.is_empty(),
        "Stop order should have triggered and filled"
    );

    // Trade consumed 6 of 8 at 1000.00 → only 2 remain.
    // Stop BUY qty=5 should spill to next level if consumption was correctly reconciled.
    let got_fill_at_1001 = fills.iter().any(|f| f.last_px == Price::from("1001.00"));
    assert!(
        got_fill_at_1001,
        "Expected fill at 1001.00 due to consumed liquidity at 1000.00 with stale entry. \
         Stale original_size was not reconciled, causing consumption to be discarded."
    );
}

#[rstest]
fn test_trade_tick_skips_seeding_when_book_already_updated(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // When deltas arrive before the trade tick (e.g., Binance), the book already
    // reflects the trade's consumed volume. Seeding would double-count consumption,
    // producing systematically pessimistic fills. Verify we skip seeding in this case.
    //
    // Book: asks 1000.00×10, 1001.00×20
    // Delta arrives with ts_event=3 reducing 1000.00→2 (trade consumed 8)
    // Trade arrives with ts_event=2 → book.ts_last(3) > trade.ts_event(2) → skip
    // Then a market BUY gets full book liquidity (not phantom-consumed)
    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        liquidity_consumption: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let bid_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("900.00"),
            Quantity::from("100.000"),
            100,
        ))
        .build();
    engine.process_order_book_delta(&bid_delta).unwrap();

    let ask1 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1000.00"),
            Quantity::from("10.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&ask1).unwrap();

    let ask2 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1001.00"),
            Quantity::from("20.000"),
            2,
        ))
        .build();
    engine.process_order_book_delta(&ask2).unwrap();

    // Delta arrives with ts_event=3 (after trade), reducing 1000.00→2
    let ask_update = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Update)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1000.00"),
            Quantity::from("2.000"),
            1,
        ))
        .ts_event(UnixNanos::from(3))
        .build();
    engine.process_order_book_delta(&ask_update).unwrap();

    // Trade tick with ts_event=2 → book.ts_last(3) > trade.ts_event(2) → skip seeding
    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1000.00"),
        Quantity::from("8.000"),
        AggressorSide::Buy,
        TradeId::new("1"),
        UnixNanos::from(2_u64),
        UnixNanos::from(2_u64),
    );
    engine.process_trade_tick(&trade);

    // Now submit a market BUY. If seeding was incorrectly applied, it would have
    // consumed 2 at 1000.00 (phantom), leaving 0 available at best ask.
    // With correct skip, the full 2 at 1000.00 should be available.
    clear_order_event_handler_messages(&order_event_handler);
    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("5.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut market_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fills: Vec<_> = saved_messages
        .iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();

    // With seeding skipped, fills should use actual book: 2 at 1000.00, 3 at 1001.00
    // If seeding had NOT been skipped, 1000.00 would be fully consumed → 0+5 at 1001.00
    let got_fill_at_1000 = fills.iter().any(|f| f.last_px == Price::from("1000.00"));
    assert!(
        got_fill_at_1000,
        "Should fill at 1000.00 from actual book (seeding should be skipped for \
         already-updated book). If all fills are at 1001.00, trade seeding double-counted."
    );
}

#[rstest]
fn test_trade_tick_seeds_consumption_when_book_ts_equals_trade_ts(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // Verifies that seeding proceeds when book.ts_last == trade.ts_event.
    // Equal timestamps don't prove deltas already reflect the trade, only
    // strictly newer book timestamps skip seeding. This pins the > guard.
    //
    // Book deltas: ts_event=1 → book.ts_last=1
    // Trade: ts_event=1 → book.ts_last(1) > trade.ts_event(1) is false → seed
    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        liquidity_consumption: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let bid_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("900.00"),
            Quantity::from("100.000"),
            100,
        ))
        .build();
    engine.process_order_book_delta(&bid_delta).unwrap();

    let ask1 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1000.00"),
            Quantity::from("10.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&ask1).unwrap();

    let ask2 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1001.00"),
            Quantity::from("10.000"),
            2,
        ))
        .build();
    engine.process_order_book_delta(&ask2).unwrap();

    // Stop trigger above best ask so it doesn't trigger on submission
    let mut stop_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1001.00"))
        .quantity(Quantity::from("5.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut stop_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    // Trade with ts_event=1 (same as book deltas) → seeding should proceed
    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1001.00"),
        Quantity::from("8.000"),
        AggressorSide::Buy,
        TradeId::new("1"),
        UnixNanos::from(1_u64),
        UnixNanos::from(1_u64),
    );
    engine.process_trade_tick(&trade);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fills: Vec<_> = saved_messages
        .iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();

    assert!(
        !fills.is_empty(),
        "Stop order should have triggered and filled"
    );

    // Trade consumed 8 of 10 at 1000.00 → only 2 remain.
    // If seeding was incorrectly skipped (>= guard), all 5 would fill at 1000.00.
    let got_fill_at_1001 = fills.iter().any(|f| f.last_px == Price::from("1001.00"));
    assert!(
        got_fill_at_1001,
        "Expected fill at 1001.00, seeding should proceed when book.ts_last == trade.ts_event. \
         If all fills at 1000.00, the guard incorrectly skipped seeding on equal timestamps."
    );
}

#[rstest]
fn test_trade_tick_seeds_consumption_for_seller_side(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // Verifies that seller-side trades correctly seed bid_consumption.
    // A SELL trade consumes bid-side liquidity, then a resting stop market SELL
    // order triggers and fills against the reduced bid book.
    //
    // Book bids: 1000.00×10, 999.00×10
    // Stop SELL trigger=999.00 (below best bid, won't trigger on submission)
    // Trade: SELL 8 @ 999.00 (consumes 8 from best bid at 1000.00, triggers stop)
    // Stop SELL qty=5 fills → should get 2 @ 1000.00 + 3 @ 999.00
    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        liquidity_consumption: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let ask_delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1100.00"),
            Quantity::from("100.000"),
            100,
        ))
        .build();
    engine.process_order_book_delta(&ask_delta).unwrap();

    let bid1 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("1000.00"),
            Quantity::from("10.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&bid1).unwrap();

    let bid2 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("999.00"),
            Quantity::from("10.000"),
            2,
        ))
        .build();
    engine.process_order_book_delta(&bid2).unwrap();

    // Stop SELL trigger below best bid so it doesn't trigger on submission
    let mut stop_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::from("999.00"))
        .quantity(Quantity::from("5.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut stop_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    // SELL trade at 999.00 size=8 triggers the stop and consumes 8 from best bid.
    // ts_event=2 > book.ts_last=1, so seeding proceeds.
    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("999.00"),
        Quantity::from("8.000"),
        AggressorSide::Sell,
        TradeId::new("1"),
        UnixNanos::from(2_u64),
        UnixNanos::from(2_u64),
    );
    engine.process_trade_tick(&trade);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fills: Vec<_> = saved_messages
        .iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();

    assert!(
        !fills.is_empty(),
        "Stop order should have triggered and filled"
    );

    let total_qty: f64 = fills.iter().map(|f| f.last_qty.as_f64()).sum();
    assert!(
        (total_qty - 5.0).abs() < 0.001,
        "Total fill qty should be 5.0, was {total_qty}"
    );

    // Trade consumed 8 of 10 at 1000.00 → only 2 remain at best bid.
    // The stop SELL should spill to 999.00.
    let got_fill_at_999 = fills.iter().any(|f| f.last_px == Price::from("999.00"));
    assert!(
        got_fill_at_999,
        "Expected fill at 999.00 due to consumed bid liquidity at 1000.00, \
         but all fills were at 1000.00. Seller-side trade consumption was not applied."
    );
}

// Regression: order rejection inside process_order must not panic when the
// event handler borrows the same cache (RefCell re-entrancy).
#[rstest]
fn test_process_order_rejection_no_refcell_reentrant_panic(
    account_id: AccountId,
    equity_aapl: Equity,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let instrument = InstrumentAny::Equity(equity_aapl);

    // Register handler that borrows the cache, mimicking ExecutionEngine::process
    let cache_clone = Rc::clone(&cache);
    let handler = TypedIntoHandler::from(move |_event: OrderEventAny| {
        let _guard = cache_clone.borrow_mut();
    });
    msgbus::register_order_event_endpoint(MessagingSwitchboard::exec_engine_process(), handler);

    let mut engine = get_order_matching_engine(instrument, None, Some(cache), None, None);

    // Sell on a Cash equity account triggers short-sell rejection
    let mut sell_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(engine.instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1"))
        .submit(true)
        .build();

    // Should not panic with "RefCell already borrowed"
    engine.process_order(&mut sell_order, account_id);
}

fn get_l1_queue_position_engine(
    instrument: InstrumentAny,
) -> (
    CachingEngine,
    Rc<RefCell<Cache>>,
    TypedIntoMessageSavingHandler<OrderEventAny>,
) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let handler = order_event_handler_with_cache(Rc::clone(&cache));

    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        queue_position: true,
        ..Default::default()
    };

    let engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        Rc::clone(&cache),
        config,
    );

    let engine = CachingEngine {
        engine,
        cache: Rc::clone(&cache),
    };

    (engine, cache, handler)
}

#[rstest]
fn test_l1_queue_position_deep_order_deferred_snapshot(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // Regression (paulbir): exact replay of deep-order scenario.
    // BUY LIMIT placed 2 ticks below BBO. Old code gave queue_ahead=0
    // so the order filled instantly when BBO dropped to its level.
    let (mut engine, _cache, handler) = get_l1_queue_position_engine(instrument_eth_usdt.clone());

    // BBO bid=54.59@600
    let quote0 = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.59"),
        Price::from("54.62"),
        Quantity::from("600.000"),
        Quantity::from("3617.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote0);

    // BUY LIMIT at 54.57, 2 ticks below BBO
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("54.57"))
        .quantity(Quantity::from("1000.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&handler);

    // Trade at BBO, not at order level
    let trade1 = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.59"),
        Quantity::from("37.000"),
        AggressorSide::Sell,
        TradeId::new("1"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_trade_tick(&trade1);

    // Quote confirms consumed liquidity
    let quote1 = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.59"),
        Price::from("54.62"),
        Quantity::from("563.000"),
        Quantity::from("3617.000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_quote_tick(&quote1);

    // More trades at BBO
    let trade2 = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.59"),
        Quantity::from("200.000"),
        AggressorSide::Sell,
        TradeId::new("2"),
        UnixNanos::from(3),
        UnixNanos::from(3),
    );
    engine.process_trade_tick(&trade2);

    let trade3 = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.59"),
        Quantity::from("363.000"),
        AggressorSide::Sell,
        TradeId::new("3"),
        UnixNanos::from(4),
        UnixNanos::from(4),
    );
    engine.process_trade_tick(&trade3);

    // BBO drops to the order's level with size=1895
    // Old code: queue=0 -> fills immediately here (wrong)
    // New code: pending resolved to 1895 -> blocks fill
    let quote2 = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.57"),
        Price::from("54.59"),
        Quantity::from("1895.000"),
        Quantity::from("200.000"),
        UnixNanos::from(5),
        UnixNanos::from(5),
    );
    engine.process_quote_tick(&quote2);

    assert_eq!(
        get_order_event_handler_messages(&handler)
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Filled(_)))
            .count(),
        0,
        "Should not fill when BBO first reaches order level"
    );

    // Trade at the order's level: queue 1895->1695, must NOT fill yet
    let trade4 = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.57"),
        Quantity::from("200.000"),
        AggressorSide::Sell,
        TradeId::new("4"),
        UnixNanos::from(6),
        UnixNanos::from(6),
    );
    engine.process_trade_tick(&trade4);

    assert_eq!(
        get_order_event_handler_messages(&handler)
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Filled(_)))
            .count(),
        0,
        "Should not fill, queue still has 1695 ahead"
    );
}

#[rstest]
#[case(OrderSide::Buy, AggressorSide::Sell, "54.59")]
#[case(OrderSide::Sell, AggressorSide::Buy, "54.62")]
fn test_l1_identical_trades_have_independent_fill_budgets(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] side: OrderSide,
    #[case] aggressor: AggressorSide,
    #[case] price: &str,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(Rc::clone(&cache));

    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        queue_position: true,
        liquidity_consumption: true,
        ..Default::default()
    };

    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(cache),
        Some(AccountType::Margin),
        Some(config),
    );

    for cycle in 0..3_u64 {
        let timestamp = cycle * 3;
        engine.process_quote_tick(&QuoteTick::new(
            instrument_eth_usdt.id(),
            Price::from("54.59"),
            Price::from("54.62"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            UnixNanos::from(timestamp),
            UnixNanos::from(timestamp),
        ));
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_eth_usdt.id())
            .side(side)
            .price(Price::from(price))
            .quantity(Quantity::from("3.000"))
            .client_order_id(ClientOrderId::new(format!("O-REPEAT-{cycle}")))
            .submit(true)
            .build();
        engine.process_order(&mut order, account_id);
        clear_order_event_handler_messages(&handler);

        for step in 1..=2_u64 {
            engine.process_trade_tick(&TradeTick::new(
                instrument_eth_usdt.id(),
                Price::from(price),
                Quantity::from("2.000"),
                aggressor,
                TradeId::new(format!("T-{}", timestamp + step)),
                UnixNanos::from(timestamp + step),
                UnixNanos::from(timestamp + step),
            ));
        }

        let quantities: Vec<Quantity> = get_order_event_handler_messages(&handler)
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill.last_qty),
                _ => None,
            })
            .collect();

        assert_eq!(
            quantities,
            vec![Quantity::from("1.000"), Quantity::from("2.000")]
        );
    }
}

#[rstest]
#[case(OrderSide::Buy, AggressorSide::Sell, "54.59")]
#[case(OrderSide::Sell, AggressorSide::Buy, "54.62")]
#[case(OrderSide::Buy, AggressorSide::NoAggressor, "54.59")]
#[case(OrderSide::Sell, AggressorSide::NoAggressor, "54.62")]
fn test_l1_trade_budget_shared_between_orders(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] side: OrderSide,
    #[case] aggressor: AggressorSide,
    #[case] price: &str,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(Rc::clone(&cache));

    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        liquidity_consumption: true,
        ..Default::default()
    };

    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(Rc::clone(&cache)),
        Some(AccountType::Margin),
        Some(config),
    );
    engine.process_quote_tick(&QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.59"),
        Price::from("54.62"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    ));

    let first_id = ClientOrderId::new("O-FIRST");
    let second_id = ClientOrderId::new("O-SECOND");
    let third_id = ClientOrderId::new("O-THIRD");

    for (id, quantity) in [
        (first_id, "1.000"),
        (second_id, "3.000"),
        (third_id, "4.000"),
    ] {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_eth_usdt.id())
            .side(side)
            .price(Price::from(price))
            .quantity(Quantity::from(quantity))
            .client_order_id(id)
            .submit(true)
            .build();
        engine.process_order(&mut order, account_id);
    }

    for step in 1..=2_u64 {
        clear_order_event_handler_messages(&handler);
        engine.process_trade_tick(&TradeTick::new(
            instrument_eth_usdt.id(),
            Price::from(price),
            Quantity::from("2.000"),
            aggressor,
            TradeId::new(format!("T-{step}")),
            UnixNanos::from(step),
            UnixNanos::from(step),
        ));

        engine.iterate(UnixNanos::from(step), AggressorSide::NoAggressor);
        engine.iterate(
            UnixNanos::from(step + 50_000_000),
            AggressorSide::NoAggressor,
        );

        let fills: Vec<_> = get_order_event_handler_messages(&handler)
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some((
                    fill.client_order_id,
                    fill.last_px,
                    fill.last_qty,
                    fill.liquidity_side,
                )),
                _ => None,
            })
            .collect();

        let expected = if step == 1 {
            vec![
                (
                    first_id,
                    Price::from(price),
                    Quantity::from("1.000"),
                    LiquiditySide::Maker,
                ),
                (
                    second_id,
                    Price::from(price),
                    Quantity::from("1.000"),
                    LiquiditySide::Maker,
                ),
            ]
        } else {
            vec![(
                second_id,
                Price::from(price),
                Quantity::from("2.000"),
                LiquiditySide::Maker,
            )]
        };

        assert_eq!(fills, expected);
        let cache = cache.borrow();
        assert_eq!(
            cache.order(&first_id).unwrap().leaves_qty(),
            Quantity::from("0.000")
        );
        assert_eq!(
            cache.order(&second_id).unwrap().leaves_qty(),
            Quantity::from(if step == 1 { "2.000" } else { "0.000" })
        );
        assert_eq!(
            cache.order(&third_id).unwrap().leaves_qty(),
            Quantity::from("4.000")
        );
    }
}

#[rstest]
#[case(OrderSide::Buy, AggressorSide::Sell, "54.59")]
#[case(OrderSide::Sell, AggressorSide::Buy, "54.62")]
fn test_l1_trade_budget_shared_with_settled_limit_order(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] side: OrderSide,
    #[case] aggressor: AggressorSide,
    #[case] price: &str,
    #[values(TimeInForce::Gtc, TimeInForce::Ioc, TimeInForce::Fok)] time_in_force: TimeInForce,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(Rc::clone(&cache));
    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(Rc::clone(&cache)),
        Some(AccountType::Margin),
        Some(OrderMatchingEngineConfig {
            trade_execution: true,
            liquidity_consumption: true,
            ..Default::default()
        }),
    );
    engine.process_quote_tick(&QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.59"),
        Price::from("54.62"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    ));
    let mut entry = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .price(Price::from(price))
        .quantity(Quantity::from("0.400"))
        .client_order_id(ClientOrderId::from("O-ENTRY"))
        .submit(true)
        .build();
    engine.process_order(&mut entry, account_id);
    clear_order_event_handler_messages(&handler);
    engine.process_trade_tick(&TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from(price),
        Quantity::from("1.000"),
        aggressor,
        TradeId::from("T-1"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    ));
    let opposite = if side == OrderSide::Buy {
        OrderSide::Sell
    } else {
        OrderSide::Buy
    };
    let mut limit = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(opposite)
        .price(Price::from(price))
        .quantity(Quantity::from("0.800"))
        .time_in_force(time_in_force)
        .client_order_id(ClientOrderId::from("O-LIMIT"))
        .submit(true)
        .build();
    engine.process_order(&mut limit, account_id);
    engine.iterate(UnixNanos::from(50_000_001), AggressorSide::NoAggressor);
    let fills: Vec<_> = get_order_event_handler_messages(&handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((
                fill.client_order_id,
                fill.order_side,
                fill.last_qty,
                fill.last_px,
                fill.liquidity_side,
            )),
            _ => None,
        })
        .collect();
    let mut expected = vec![(
        entry.client_order_id(),
        side,
        Quantity::from("0.400"),
        Price::from(price),
        LiquiditySide::Maker,
    )];

    if time_in_force != TimeInForce::Fok {
        expected.push((
            limit.client_order_id(),
            opposite,
            Quantity::from("0.600"),
            Price::from(price),
            LiquiditySide::Taker,
        ));
    }
    assert_eq!(fills, expected);
    let cached = cache.borrow();
    assert_eq!(
        cached.order(&entry.client_order_id()).unwrap().leaves_qty(),
        Quantity::from("0.000")
    );
    let limit = cached.order(&limit.client_order_id()).unwrap();
    assert_eq!(
        limit.leaves_qty(),
        Quantity::from(if time_in_force == TimeInForce::Fok {
            "0.800"
        } else {
            "0.200"
        })
    );
    assert_eq!(
        limit.status(),
        if time_in_force == TimeInForce::Gtc {
            OrderStatus::PartiallyFilled
        } else {
            OrderStatus::Canceled
        }
    );
    drop(limit);
    drop(cached);

    let mut remaining = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .price(Price::from(price))
        .quantity(Quantity::from("0.600"))
        .client_order_id(ClientOrderId::from("O-REMAINING"))
        .submit(true)
        .build();
    clear_order_event_handler_messages(&handler);
    engine.process_order(&mut remaining, account_id);
    engine.iterate(UnixNanos::from(50_000_002), AggressorSide::NoAggressor);
    let quantities: Vec<_> = get_order_event_handler_messages(&handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((fill.client_order_id, fill.last_qty)),
            _ => None,
        })
        .collect();
    let expected = if time_in_force == TimeInForce::Fok {
        vec![(remaining.client_order_id(), Quantity::from("0.600"))]
    } else {
        vec![]
    };
    assert_eq!(quantities, expected);
}

#[rstest]
#[case(OrderSide::Buy, AggressorSide::Sell, "54.59")]
#[case(OrderSide::Sell, AggressorSide::Buy, "54.62")]
fn test_l1_trade_budget_replenishes_only_on_fresh_data(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] side: OrderSide,
    #[case] aggressor: AggressorSide,
    #[case] price: &str,
    #[values("trade", "quote", "depth", "bar-last", "bar-quote")] source: &str,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(Rc::clone(&cache));
    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(Rc::clone(&cache)),
        Some(AccountType::Margin),
        Some(OrderMatchingEngineConfig {
            trade_execution: true,
            liquidity_consumption: true,
            ..Default::default()
        }),
    );
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .price(Price::from(price))
        .quantity(Quantity::from("2.000"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&handler);
    let trade = |ts, id| {
        TradeTick::new(
            instrument_eth_usdt.id(),
            Price::from(price),
            Quantity::from("1.000"),
            aggressor,
            TradeId::from(id),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };
    let quote = |ts| {
        QuoteTick::new(
            instrument_eth_usdt.id(),
            Price::from(price),
            Price::from(price),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };
    let depth = |ts| {
        let mut bids = [BookOrder::default(); DEPTH10_LEN];
        let mut asks = [BookOrder::default(); DEPTH10_LEN];
        bids[0] = BookOrder::new(
            OrderSide::Buy,
            Price::from(price),
            Quantity::from("1.000"),
            1,
        );
        asks[0] = BookOrder::new(
            OrderSide::Sell,
            Price::from(price),
            Quantity::from("1.000"),
            2,
        );
        OrderBookDepth::new(
            instrument_eth_usdt.id(),
            bids,
            asks,
            [0; DEPTH10_LEN],
            [0; DEPTH10_LEN],
            0,
            2,
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };
    engine.process_trade_tick(&trade(10, "T-1"));
    engine.iterate(UnixNanos::from(10), AggressorSide::NoAggressor);
    engine.process_trade_tick(&trade(9, "T-STALE"));
    engine.process_quote_tick(&quote(9));
    engine.process_order_book_depth(&depth(9)).unwrap();
    let fills: Vec<_> = get_order_event_handler_messages(&handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((fill.last_qty, fill.last_px, fill.liquidity_side)),
            _ => None,
        })
        .collect();
    assert_eq!(
        fills,
        vec![(
            Quantity::from("1.000"),
            Price::from(price),
            LiquiditySide::Maker
        )]
    );
    assert_eq!(
        cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .leaves_qty(),
        Quantity::from("1.000")
    );
    clear_order_event_handler_messages(&handler);

    match source {
        "trade" => engine.process_trade_tick(&trade(11, "T-2")),
        "quote" => engine.process_quote_tick(&quote(11)),
        "depth" => engine.process_order_book_depth(&depth(11)).unwrap(),
        "bar-last" => {
            let bar_price = Price::from(if side == OrderSide::Buy {
                "54.58"
            } else {
                "54.63"
            });
            let bar_type = BarType::from(
                format!("{}-1-MINUTE-LAST-EXTERNAL", instrument_eth_usdt.id()).as_str(),
            );
            engine.process_bar(&Bar::new(
                bar_type,
                bar_price,
                bar_price,
                bar_price,
                bar_price,
                Quantity::from("4.000"),
                UnixNanos::from(11),
                UnixNanos::from(11),
            ));
        }
        "bar-quote" => {
            for price_type in ["BID", "ASK"] {
                let bar_type = BarType::from(
                    format!(
                        "{}-1-MINUTE-{price_type}-EXTERNAL",
                        instrument_eth_usdt.id()
                    )
                    .as_str(),
                );
                let volume = match (side, price_type) {
                    (OrderSide::Buy, "ASK") | (OrderSide::Sell, "BID") => Quantity::from("4.000"),
                    _ => Quantity::from("0.000"),
                };
                let bar_price = Price::from(price);
                engine.process_bar(&Bar::new(
                    bar_type,
                    bar_price,
                    bar_price,
                    bar_price,
                    bar_price,
                    volume,
                    UnixNanos::from(11),
                    UnixNanos::from(11),
                ));
            }
        }
        _ => unreachable!(),
    }
    engine.iterate(UnixNanos::from(11), AggressorSide::NoAggressor);
    let fills: Vec<_> = get_order_event_handler_messages(&handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((fill.last_qty, fill.last_px, fill.liquidity_side)),
            _ => None,
        })
        .collect();
    assert_eq!(
        fills,
        vec![(
            Quantity::from("1.000"),
            Price::from(price),
            LiquiditySide::Maker
        )]
    );
    assert_eq!(
        cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .leaves_qty(),
        Quantity::from("0.000")
    );
}

#[rstest]
#[case(OrderSide::Buy, AggressorSide::Sell)]
#[case(OrderSide::Sell, AggressorSide::Buy)]
fn test_l1_cached_trade_keeps_market_liquidity_depleted(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] side: OrderSide,
    #[case] aggressor: AggressorSide,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(Rc::clone(&cache));
    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(Rc::clone(&cache)),
        Some(AccountType::Margin),
        Some(OrderMatchingEngineConfig {
            trade_execution: true,
            liquidity_consumption: true,
            ..Default::default()
        }),
    );
    let cached_trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.60"),
        Quantity::from("1.000"),
        aggressor,
        TradeId::from("T-CACHED"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );

    for id in ["O-FIRST", "O-REPLAY"] {
        engine.process_trade_tick(&cached_trade);
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_eth_usdt.id())
            .side(side)
            .quantity(Quantity::from("1.000"))
            .time_in_force(TimeInForce::Ioc)
            .client_order_id(ClientOrderId::from(id))
            .submit(true)
            .build();
        engine.process_order(&mut order, account_id);
    }
    let fills: Vec<_> = get_order_event_handler_messages(&handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((
                fill.client_order_id,
                fill.order_side,
                fill.last_qty,
                fill.last_px,
                fill.liquidity_side,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        fills,
        vec![(
            ClientOrderId::from("O-FIRST"),
            side,
            Quantity::from("1.000"),
            Price::from("54.60"),
            LiquiditySide::Taker
        )]
    );
    let cache = cache.borrow();
    let replay = cache.order(&ClientOrderId::from("O-REPLAY")).unwrap();
    assert_eq!(replay.status(), OrderStatus::Canceled);
    assert_eq!(replay.leaves_qty(), Quantity::from("1.000"));
}

#[rstest]
#[case(OrderSide::Buy, AggressorSide::Buy, "54.63", "54.64", "54.65")]
#[case(OrderSide::Sell, AggressorSide::Sell, "54.58", "54.57", "54.56")]
fn test_l1_trade_triggered_stop_market_preserves_residual_fill(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] side: OrderSide,
    #[case] aggressor: AggressorSide,
    #[case] trigger: &str,
    #[case] trade_price: &str,
    #[case] residual_price: &str,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(Rc::clone(&cache));
    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(Rc::clone(&cache)),
        Some(AccountType::Margin),
        Some(OrderMatchingEngineConfig {
            trade_execution: true,
            liquidity_consumption: true,
            ..Default::default()
        }),
    );
    engine.process_quote_tick(&QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.59"),
        Price::from("54.62"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    ));
    let mut order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .trigger_type(TriggerType::LastPrice)
        .trigger_price(Price::from(trigger))
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&handler);
    engine.process_trade_tick(&TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from(trade_price),
        Quantity::from("0.100"),
        aggressor,
        TradeId::from("T-STOP"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    ));
    engine.iterate(UnixNanos::from(1), AggressorSide::NoAggressor);
    engine.iterate(UnixNanos::from(50_000_001), AggressorSide::NoAggressor);
    let fills: Vec<_> = get_order_event_handler_messages(&handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((
                fill.client_order_id,
                fill.order_side,
                fill.last_qty,
                fill.last_px,
                fill.liquidity_side,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        fills,
        vec![
            (
                order.client_order_id(),
                side,
                Quantity::from("0.100"),
                Price::from(trade_price),
                LiquiditySide::Taker
            ),
            (
                order.client_order_id(),
                side,
                Quantity::from("0.900"),
                Price::from(residual_price),
                LiquiditySide::Taker
            ),
        ]
    );
    let cache = cache.borrow();
    let order = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.leaves_qty(), Quantity::from("0.000"));
    assert!(!engine.order_exists(order.client_order_id()));
}

#[rstest]
#[case(OrderSide::Buy, AggressorSide::Buy, ("54.64", "54.70", "54.65", "54.65"))]
#[case(OrderSide::Sell, AggressorSide::Sell, ("54.57", "54.50", "54.55", "54.55"))]
#[case(OrderSide::Buy, AggressorSide::Sell, ("54.64", "54.70", "54.75", "54.70"))]
#[case(OrderSide::Sell, AggressorSide::Buy, ("54.57", "54.50", "54.45", "54.50"))]
fn test_l1_trade_triggered_stop_limit_preserves_taker_price(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] side: OrderSide,
    #[case] aggressor: AggressorSide,
    #[case] prices: (&str, &str, &str, &str),
    #[values(false, true)] liquidity_consumption: bool,
) {
    let (trigger, limit, trade_price, expected_price) = prices;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(Rc::clone(&cache));

    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        liquidity_consumption,
        ..Default::default()
    };

    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(cache),
        Some(AccountType::Margin),
        Some(config),
    );
    engine.process_quote_tick(&QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.59"),
        Price::from("54.62"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    ));
    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .trigger_type(TriggerType::LastPrice)
        .trigger_price(Price::from(trigger))
        .price(Price::from(limit))
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&handler);
    engine.process_trade_tick(&TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from(trade_price),
        Quantity::from("2.000"),
        aggressor,
        TradeId::new("T-TRIGGER"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    ));

    let fills: Vec<_> = get_order_event_handler_messages(&handler)
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((
                fill.client_order_id,
                fill.last_px,
                fill.last_qty,
                fill.liquidity_side,
            )),
            _ => None,
        })
        .collect();

    assert_eq!(
        fills,
        vec![(
            order.client_order_id(),
            Price::from(expected_price),
            Quantity::from("1.000"),
            LiquiditySide::Taker
        )]
    );
}

#[rstest]
fn test_l1_queue_position_at_bbo_trades_decrement_queue(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // Regression (paulbir): replay of at-the-top scenario.
    // BUY LIMIT at BBO with queue=600. Three trades (37+200+363=600)
    // between quotes. Old code skipped trade decrements for L1.
    let (mut engine, _cache, handler) = get_l1_queue_position_engine(instrument_eth_usdt.clone());

    // BBO bid=54.59@600
    let quote0 = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.59"),
        Price::from("54.62"),
        Quantity::from("600.000"),
        Quantity::from("3617.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote0);

    // BUY LIMIT at BBO
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("54.59"))
        .quantity(Quantity::from("100.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&handler);

    // Trade 37 @ BBO -> queue 600->563
    let trade1 = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.59"),
        Quantity::from("37.000"),
        AggressorSide::Sell,
        TradeId::new("1"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_trade_tick(&trade1);
    assert!(
        get_order_event_handler_messages(&handler)
            .iter()
            .all(|e| !matches!(e, OrderEventAny::Filled(_))),
        "Should not fill after first trade"
    );

    // Quote confirms consumed liquidity
    let quote1 = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.59"),
        Price::from("54.62"),
        Quantity::from("563.000"),
        Quantity::from("3617.000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_quote_tick(&quote1);

    // Trade 200 @ BBO -> queue 563->363
    let trade2 = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.59"),
        Quantity::from("200.000"),
        AggressorSide::Sell,
        TradeId::new("2"),
        UnixNanos::from(3),
        UnixNanos::from(3),
    );
    engine.process_trade_tick(&trade2);
    assert!(
        get_order_event_handler_messages(&handler)
            .iter()
            .all(|e| !matches!(e, OrderEventAny::Filled(_))),
        "Should not fill after second trade"
    );

    // Trade 363 @ BBO -> queue 363->0, excess=0 (exact match)
    let trade3 = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.59"),
        Quantity::from("363.000"),
        AggressorSide::Sell,
        TradeId::new("3"),
        UnixNanos::from(4),
        UnixNanos::from(4),
    );
    engine.process_trade_tick(&trade3);
    assert!(
        get_order_event_handler_messages(&handler)
            .iter()
            .all(|e| !matches!(e, OrderEventAny::Filled(_))),
        "Should not fill when trade exactly depletes queue (zero excess)"
    );

    // Queue exhausted. Next trade through fills the order.
    let trade4 = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("54.59"),
        Quantity::from("100.000"),
        AggressorSide::Sell,
        TradeId::new("4"),
        UnixNanos::from(5),
        UnixNanos::from(5),
    );
    engine.process_trade_tick(&trade4);

    let fills: Vec<_> = get_order_event_handler_messages(&handler)
        .iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(fills.len(), 1, "Should fill after queue fully exhausted");
    assert_eq!(fills[0].last_qty, Quantity::from("100.000"));
}

// A trade printing through the order's price must not bypass an active
// queue. With `queue_ahead > 0` the order does not fill even when the
// trade price crosses through.
#[rstest]
#[case::buy(OrderSide::Buy, "99.00", "98.00", AggressorSide::Sell)]
#[case::sell(OrderSide::Sell, "101.00", "102.00", AggressorSide::Buy)]
fn test_l1_queue_position_cross_through_with_queue_ahead_does_not_fill(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] order_side: OrderSide,
    #[case] order_price: &str,
    #[case] trade_price: &str,
    #[case] aggressor_side: AggressorSide,
) {
    let (mut engine, _cache, handler) = get_l1_queue_position_engine(instrument_eth_usdt.clone());

    let quote0 = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("99.00"),
        Price::from("101.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote0);

    // Limit at the BBO: tracked queue_ahead = 10
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .price(Price::from(order_price))
        .quantity(Quantity::from("5.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&handler);

    // Trade prints through the order price.
    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from(trade_price),
        Quantity::from("5.000"),
        aggressor_side,
        TradeId::new("1"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_trade_tick(&trade);

    assert_eq!(
        get_order_event_handler_messages(&handler)
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Filled(_)))
            .count(),
        0,
        "cross-through trade must not fill while queue_ahead > 0",
    );
}

#[rstest]
fn test_l1_queue_position_trade_partial_does_not_fill(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // A trade smaller than the queue does not trigger a fill.
    let (mut engine, _cache, handler) = get_l1_queue_position_engine(instrument_eth_usdt.clone());

    let quote0 = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote0);

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("100.00"))
        .quantity(Quantity::from("5.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&handler);

    // Trade of 5 partially consumes queue (10->5)
    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Quantity::from("5.000"),
        AggressorSide::Sell,
        TradeId::new("1"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_trade_tick(&trade);

    assert_eq!(
        get_order_event_handler_messages(&handler)
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Filled(_)))
            .count(),
        0,
        "Should not fill when queue only partially consumed"
    );
}

#[rstest]
#[case(OrderSide::Buy, "100.00", AggressorSide::Sell)]
#[case(OrderSide::Sell, "101.00", AggressorSide::Buy)]
fn test_l1_queue_position_quote_size_caps_queue(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] order_side: OrderSide,
    #[case] order_price: &str,
    #[case] aggressor_side: AggressorSide,
    #[values("0.000", "500.000")] displayed_size: &str,
) {
    let (mut engine, _cache, handler) = get_l1_queue_position_engine(instrument_eth_usdt.clone());
    let price = Price::from(order_price);
    let displayed_size = Quantity::from(displayed_size);

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("3000.000"),
        Quantity::from("4000.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(order_side)
        .price(price)
        .quantity(Quantity::from("2.000"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&handler);

    let reduced_quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        quote.bid_price,
        quote.ask_price,
        if order_side == OrderSide::Buy {
            displayed_size
        } else {
            quote.bid_size
        },
        if order_side == OrderSide::Sell {
            displayed_size
        } else {
            quote.ask_size
        },
        UnixNanos::from(1),
        UnixNanos::from(1),
    );

    engine.process_quote_tick(&reduced_quote);

    // New liquidity must not move the resting order back in the queue
    let increased_quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        quote.bid_price,
        quote.ask_price,
        Quantity::from("5000.000"),
        Quantity::from("6000.000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_quote_tick(&increased_quote);
    assert_eq!(get_order_event_handler_messages(&handler), vec![]);

    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        price,
        displayed_size + Quantity::from("1.000"),
        aggressor_side,
        TradeId::new("1"),
        UnixNanos::from(3),
        UnixNanos::from(3),
    );
    engine.process_trade_tick(&trade);

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(events.len(), 1);

    let OrderEventAny::Filled(fill) = &events[0] else {
        panic!("Expected a fill, received {:?}", events[0]);
    };

    assert_eq!(fill.client_order_id, order.client_order_id());
    assert_eq!(fill.order_side, order_side);
    assert_eq!(fill.last_px, price);
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
}

#[rstest]
fn test_l1_queue_position_full_example(account_id: AccountId, instrument_eth_usdt: InstrumentAny) {
    // Quote sizes above the remaining queue preserve trade-driven progress
    let (mut engine, _cache, handler) = get_l1_queue_position_engine(instrument_eth_usdt.clone());

    let quote0 = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote0);

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("100.00"))
        .quantity(Quantity::from("2.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&handler);

    // Trade 3 at 100 -> ahead: 10->7
    let trade1 = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Quantity::from("3.000"),
        AggressorSide::Sell,
        TradeId::new("1"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_trade_tick(&trade1);
    assert!(
        get_order_event_handler_messages(&handler)
            .iter()
            .all(|e| !matches!(e, OrderEventAny::Filled(_)))
    );

    // Displayed size remains above the remaining queue
    let quote1 = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("8.000"),
        Quantity::from("10.000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_quote_tick(&quote1);

    // Trade 4 at 100 -> ahead: 7->3
    let trade2 = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Quantity::from("4.000"),
        AggressorSide::Sell,
        TradeId::new("2"),
        UnixNanos::from(3),
        UnixNanos::from(3),
    );
    engine.process_trade_tick(&trade2);
    assert!(
        get_order_event_handler_messages(&handler)
            .iter()
            .all(|e| !matches!(e, OrderEventAny::Filled(_)))
    );

    // Quote size increase does not affect queue
    let quote2 = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("15.000"),
        Quantity::from("10.000"),
        UnixNanos::from(4),
        UnixNanos::from(4),
    );
    engine.process_quote_tick(&quote2);

    // Trade 2 at 100 -> ahead: 3->1
    let trade3 = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Quantity::from("2.000"),
        AggressorSide::Sell,
        TradeId::new("3"),
        UnixNanos::from(5),
        UnixNanos::from(5),
    );
    engine.process_trade_tick(&trade3);
    assert!(
        get_order_event_handler_messages(&handler)
            .iter()
            .all(|e| !matches!(e, OrderEventAny::Filled(_)))
    );

    // Trade 3 at 100 -> ahead: 1->0, excess=2, fill=min(2,2)=2
    let trade4 = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Quantity::from("3.000"),
        AggressorSide::Sell,
        TradeId::new("4"),
        UnixNanos::from(6),
        UnixNanos::from(6),
    );
    engine.process_trade_tick(&trade4);

    let fills: Vec<_> = get_order_event_handler_messages(&handler)
        .iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].last_qty, Quantity::from("2.000"));
}

#[rstest]
#[case::bid_drop(OrderSide::Buy, "100.00", "99.00", "101.00", AggressorSide::Sell)]
#[case::ask_rise(OrderSide::Sell, "101.00", "100.00", "102.00", AggressorSide::Buy)]
fn test_l1_queue_position_quote_retreat_clears_queue(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] side: OrderSide,
    #[case] limit: &str,
    #[case] next_bid: &str,
    #[case] next_ask: &str,
    #[case] aggressor: AggressorSide,
) {
    let (mut engine, cache, handler) = get_l1_queue_position_engine(instrument_eth_usdt.clone());

    let quote0 = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote0);

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .price(Price::from(limit))
        .quantity(Quantity::from("2.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&handler);

    let quote1 = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from(next_bid),
        Price::from(next_ask),
        Quantity::from("5.000"),
        Quantity::from("10.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_quote_tick(&quote1);

    // Trade at order level should fill (queue was cleared)
    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from(limit),
        Quantity::from("2.000"),
        aggressor,
        TradeId::new("1"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_trade_tick(&trade);

    let messages = get_order_event_handler_messages(&handler);
    assert_eq!(messages.len(), 1);

    let OrderEventAny::Filled(fill) = &messages[0] else {
        panic!("Expected queue fill")
    };

    assert_eq!(fill.client_order_id, order.client_order_id());
    assert_eq!(fill.order_side, side);
    assert_eq!(fill.last_px, Price::from(limit));
    assert_eq!(fill.last_qty, Quantity::from("2.000"));
    assert_eq!(fill.liquidity_side, LiquiditySide::Maker);
    assert_eq!(
        cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .status(),
        OrderStatus::Filled
    );
}

#[rstest]
fn test_l1_queue_position_pending_not_stuck_after_zero_size_quote(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // Zero-size L1 quote before a price drop must not stall the pending order.
    let (mut engine, _cache, handler) = get_l1_queue_position_engine(instrument_eth_usdt.clone());

    // BBO at 100/101
    let quote0 = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("500.000"),
        Quantity::from("500.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote0);

    // BUY LIMIT at 99.00, behind BBO -> pending
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("99.00"))
        .quantity(Quantity::from("5.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&handler);

    // Zero-size bid update (venue clears the level)
    let quote1 = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("0.000"),
        Quantity::from("500.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_quote_tick(&quote1);

    // Bid drops past order level (100 -> 98, skipping 99)
    let quote2 = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("98.00"),
        Price::from("99.00"),
        Quantity::from("300.000"),
        Quantity::from("200.000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_quote_tick(&quote2);

    // Trade at order level should fill (queue cleared by price drop)
    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("99.00"),
        Quantity::from("5.000"),
        AggressorSide::Sell,
        TradeId::new("1"),
        UnixNanos::from(3),
        UnixNanos::from(3),
    );
    engine.process_trade_tick(&trade);

    assert_eq!(
        get_order_event_handler_messages(&handler)
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Filled(_)))
            .count(),
        1,
    );
}

#[rstest]
fn test_l1_queue_position_pending_resolved_by_any_side_trade(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // A trade through a pending level resolves it regardless of aggressor
    // side. A buyer trade at 98 still proves the market reached 98, so a
    // BUY pending at 99 is crossed even though the trade is buyer-initiated.
    // The resolve moves it to queue_ahead(0); a follow-up seller trade at
    // the order level then fills it immediately.
    let (mut engine, _cache, handler) = get_l1_queue_position_engine(instrument_eth_usdt.clone());

    let quote0 = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("100.00"),
        Price::from("101.00"),
        Quantity::from("500.000"),
        Quantity::from("500.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote0);

    // BUY LIMIT at 99.00, behind BBO -> pending
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("99.00"))
        .quantity(Quantity::from("5.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&handler);

    // Buyer trade at 98 crosses through 99 (opposite aggressor side).
    // This resolves the pending → queue_ahead with 0 ahead, but does NOT
    // fill because the ask is still at 101.
    let trade1 = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("98.00"),
        Quantity::from("5.000"),
        AggressorSide::Buy,
        TradeId::new("1"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_trade_tick(&trade1);

    assert_eq!(
        get_order_event_handler_messages(&handler)
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Filled(_)))
            .count(),
        0,
    );

    // Seller trade at 99 now fills because queue was already resolved
    let trade2 = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("99.00"),
        Quantity::from("5.000"),
        AggressorSide::Sell,
        TradeId::new("2"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_trade_tick(&trade2);

    assert_eq!(
        get_order_event_handler_messages(&handler)
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Filled(_)))
            .count(),
        1,
    );
}

fn get_l3_queue_position_engine(
    instrument: InstrumentAny,
) -> (
    CachingEngine,
    Rc<RefCell<Cache>>,
    TypedIntoMessageSavingHandler<OrderEventAny>,
) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let handler = order_event_handler_with_cache(Rc::clone(&cache));

    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        queue_position: true,
        ..Default::default()
    };

    let engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L3_MBO,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        Rc::clone(&cache),
        config,
    );

    let engine = CachingEngine {
        engine,
        cache: Rc::clone(&cache),
    };

    (engine, cache, handler)
}

fn process_l3_ask_delta(
    engine: &mut OrderMatchingEngine,
    instrument_id: InstrumentId,
    action: BookAction,
    order_id: u64,
    size: &str,
    sequence: u64,
) {
    let delta = OrderBookDeltaTestBuilder::new(instrument_id)
        .book_action(action)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("100.00"),
            Quantity::from(size),
            order_id,
        ))
        .sequence(sequence)
        .ts_event(UnixNanos::from(sequence))
        .ts_init(UnixNanos::from(sequence))
        .build();
    engine.process_order_book_delta(&delta).unwrap();
}

fn process_buyer_trade(
    engine: &mut OrderMatchingEngine,
    instrument_id: InstrumentId,
    size: &str,
    trade_id: &str,
    ts: u64,
) {
    let trade = TradeTick::new(
        instrument_id,
        Price::from("100.00"),
        Quantity::from(size),
        AggressorSide::Buy,
        TradeId::new(trade_id),
        UnixNanos::from(ts),
        UnixNanos::from(ts),
    );
    engine.process_trade_tick(&trade);
}

fn rest_sell_limit_at_100(
    engine: &mut CachingEngine,
    instrument_id: InstrumentId,
    account_id: AccountId,
    quantity: &str,
) {
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .price(Price::from("100.00"))
        .quantity(Quantity::from(quantity))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
}

fn get_fill_quantities(handler: &TypedIntoMessageSavingHandler<OrderEventAny>) -> Vec<Quantity> {
    get_order_event_handler_messages(handler)
        .iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f.last_qty),
            _ => None,
        })
        .collect()
}

#[rstest]
fn test_l3_queue_position_stranger_cancel_advances_queue_by_canceled_size_only(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // Core repro for #4370: two strangers (5+5) rest ahead. One cancels
    // (per-order DELETE), so 5 remains genuinely ahead. A 5-lot trade
    // consumes only that remaining stranger and must not fill us; the
    // next trade through fills us.
    let (mut engine, _cache, handler) = get_l3_queue_position_engine(instrument_eth_usdt.clone());
    let instrument_id = instrument_eth_usdt.id();

    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 1, "5.000", 1);
    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 2, "5.000", 2);

    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);

    // Stranger 1 cancels: queue advances 10 -> 5, not to zero
    process_l3_ask_delta(
        &mut engine,
        instrument_id,
        BookAction::Delete,
        1,
        "5.000",
        3,
    );

    // 5-lot trade consumes exactly the remaining stranger
    process_buyer_trade(&mut engine, instrument_id, "5.000", "1", 4);
    assert_eq!(
        get_fill_quantities(&handler),
        Vec::<Quantity>::new(),
        "trade only consumed the stranger still ahead, must not fill",
    );

    // Queue now exhausted: the next trade fills us
    process_buyer_trade(&mut engine, instrument_id, "5.000", "2", 5);
    assert_eq!(get_fill_quantities(&handler), vec![Quantity::from("5.000")]);
}

#[rstest]
fn test_l3_queue_position_delete_behind_does_not_advance_queue(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // A stranger that arrives after us sits behind us in the queue;
    // its cancel must not advance our position.
    let (mut engine, _cache, handler) = get_l3_queue_position_engine(instrument_eth_usdt.clone());
    let instrument_id = instrument_eth_usdt.id();

    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 1, "5.000", 1);

    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);

    // Stranger 2 joins behind us, then cancels: queue stays at 5
    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 2, "5.000", 2);
    process_l3_ask_delta(
        &mut engine,
        instrument_id,
        BookAction::Delete,
        2,
        "5.000",
        3,
    );

    process_buyer_trade(&mut engine, instrument_id, "5.000", "1", 4);
    assert_eq!(
        get_fill_quantities(&handler),
        Vec::<Quantity>::new(),
        "trade only consumed the stranger ahead, must not fill",
    );

    process_buyer_trade(&mut engine, instrument_id, "2.000", "2", 5);
    assert_eq!(get_fill_quantities(&handler), vec![Quantity::from("2.000")]);
}

#[rstest]
fn test_l3_queue_position_fill_delta_after_trade_does_not_double_advance(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // MBO feeds emit both the trade tick and the book DELETE removing
    // the filled resting order. The queue must advance once, not twice.
    let (mut engine, _cache, handler) = get_l3_queue_position_engine(instrument_eth_usdt.clone());
    let instrument_id = instrument_eth_usdt.id();

    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 1, "5.000", 1);
    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 2, "5.000", 2);

    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);

    // Trade consumes stranger 1: queue 10 -> 5
    process_buyer_trade(&mut engine, instrument_id, "5.000", "1", 3);
    assert_eq!(get_fill_quantities(&handler), Vec::<Quantity>::new());

    // The fill's book delta removes stranger 1: already accounted for
    process_l3_ask_delta(
        &mut engine,
        instrument_id,
        BookAction::Delete,
        1,
        "5.000",
        4,
    );

    // Trade consumes stranger 2 exactly: queue 5 -> 0, no fill yet
    process_buyer_trade(&mut engine, instrument_id, "5.000", "2", 5);
    assert_eq!(
        get_fill_quantities(&handler),
        Vec::<Quantity>::new(),
        "queue must not double-advance from trade plus its fill delta",
    );

    process_buyer_trade(&mut engine, instrument_id, "3.000", "3", 6);
    assert_eq!(get_fill_quantities(&handler), vec![Quantity::from("3.000")]);
}

#[rstest]
fn test_l3_queue_position_delete_after_partial_trade_advances_by_tracked_size(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // A trade partially consumes the front stranger; a later DELETE for it
    // (carrying its stale original size) must advance the queue by the
    // remaining tracked size only.
    let (mut engine, _cache, handler) = get_l3_queue_position_engine(instrument_eth_usdt.clone());
    let instrument_id = instrument_eth_usdt.id();

    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 1, "5.000", 1);
    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 2, "5.000", 2);

    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);

    // Trade partially consumes stranger 1: queue 10 -> 7, tracked 1 = 2
    process_buyer_trade(&mut engine, instrument_id, "3.000", "1", 3);
    assert_eq!(get_fill_quantities(&handler), Vec::<Quantity>::new());

    // Stranger 1 cancels; the delta carries the original 5 but only the
    // tracked 2 remains ahead: queue 7 -> 5
    process_l3_ask_delta(
        &mut engine,
        instrument_id,
        BookAction::Delete,
        1,
        "5.000",
        4,
    );

    process_buyer_trade(&mut engine, instrument_id, "5.000", "2", 5);
    assert_eq!(
        get_fill_quantities(&handler),
        Vec::<Quantity>::new(),
        "trade only consumed the remaining stranger, must not fill",
    );

    process_buyer_trade(&mut engine, instrument_id, "2.000", "3", 6);
    assert_eq!(get_fill_quantities(&handler), vec![Quantity::from("2.000")]);
}

#[rstest]
fn test_l3_queue_position_stranger_price_move_advances_queue(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // A stranger ahead modifying to a different price leaves the level:
    // the queue advances by its full tracked size.
    let (mut engine, _cache, handler) = get_l3_queue_position_engine(instrument_eth_usdt.clone());
    let instrument_id = instrument_eth_usdt.id();

    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 1, "5.000", 1);
    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 2, "5.000", 2);

    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);

    // Stranger 1 moves to 101.00: queue 10 -> 5
    let price_move = OrderBookDeltaTestBuilder::new(instrument_id)
        .book_action(BookAction::Update)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("101.00"),
            Quantity::from("5.000"),
            1,
        ))
        .sequence(3)
        .ts_event(UnixNanos::from(3))
        .ts_init(UnixNanos::from(3))
        .build();
    engine.process_order_book_delta(&price_move).unwrap();

    process_buyer_trade(&mut engine, instrument_id, "5.000", "1", 4);
    assert_eq!(
        get_fill_quantities(&handler),
        Vec::<Quantity>::new(),
        "trade only consumed the stranger still ahead, must not fill",
    );

    process_buyer_trade(&mut engine, instrument_id, "2.000", "2", 5);
    assert_eq!(get_fill_quantities(&handler), vec![Quantity::from("2.000")]);
}

#[rstest]
fn test_l3_queue_position_aggregate_cap_then_granular_delete_no_double_advance(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // An F_MBP-flagged update falls back to level-wide capping, which must
    // mirror into the tracked orders so a later granular DELETE for an
    // already-capped-away order does not advance the queue again.
    let (mut engine, _cache, handler) = get_l3_queue_position_engine(instrument_eth_usdt.clone());
    let instrument_id = instrument_eth_usdt.id();

    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 1, "5.000", 1);
    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 2, "5.000", 2);

    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);

    // Aggregate update caps the level to 2: queue 10 -> 2
    let aggregate_cap = OrderBookDeltaTestBuilder::new(instrument_id)
        .book_action(BookAction::Update)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("100.00"),
            Quantity::from("2.000"),
            0,
        ))
        .flags(RecordFlag::F_MBP as u8)
        .sequence(3)
        .ts_event(UnixNanos::from(3))
        .ts_init(UnixNanos::from(3))
        .build();
    engine.process_order_book_delta(&aggregate_cap).unwrap();

    // Stranger 1 was already capped away: queue stays at 2
    process_l3_ask_delta(
        &mut engine,
        instrument_id,
        BookAction::Delete,
        1,
        "5.000",
        4,
    );

    process_buyer_trade(&mut engine, instrument_id, "2.000", "1", 5);
    assert_eq!(
        get_fill_quantities(&handler),
        Vec::<Quantity>::new(),
        "trade only consumed the capped queue, must not fill",
    );

    process_buyer_trade(&mut engine, instrument_id, "2.000", "2", 6);
    assert_eq!(get_fill_quantities(&handler), vec![Quantity::from("2.000")]);
}

#[rstest]
fn test_l3_queue_position_aggregate_delete_then_granular_update_stays_front(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // An F_MBP-flagged delete falls back to level-wide clearing, which must
    // mirror into the tracked orders so a later granular update for a
    // formerly tracked order cannot resurrect the queue.
    let (mut engine, _cache, handler) = get_l3_queue_position_engine(instrument_eth_usdt.clone());
    let instrument_id = instrument_eth_usdt.id();

    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 1, "5.000", 1);
    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 2, "5.000", 2);

    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);

    // Aggregate delete clears the level: queue 10 -> 0
    let aggregate_delete = OrderBookDeltaTestBuilder::new(instrument_id)
        .book_action(BookAction::Delete)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("100.00"),
            Quantity::from("0.000"),
            0,
        ))
        .flags(RecordFlag::F_MBP as u8)
        .sequence(3)
        .ts_event(UnixNanos::from(3))
        .ts_init(UnixNanos::from(3))
        .build();
    engine.process_order_book_delta(&aggregate_delete).unwrap();

    // A granular size increase for a formerly tracked order must not
    // re-grow the cleared queue
    process_l3_ask_delta(
        &mut engine,
        instrument_id,
        BookAction::Update,
        1,
        "8.000",
        4,
    );

    process_buyer_trade(&mut engine, instrument_id, "2.000", "1", 5);
    assert_eq!(get_fill_quantities(&handler), vec![Quantity::from("2.000")]);
}

fn get_l2_queue_position_engine(
    instrument: InstrumentAny,
) -> (
    CachingEngine,
    Rc<RefCell<Cache>>,
    TypedIntoMessageSavingHandler<OrderEventAny>,
) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let handler = order_event_handler_with_cache(Rc::clone(&cache));

    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        queue_position: true,
        ..Default::default()
    };

    let engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        Rc::clone(&cache),
        config,
    );

    let engine = CachingEngine {
        engine,
        cache: Rc::clone(&cache),
    };

    (engine, cache, handler)
}

fn process_l2_ask_level_delta(
    engine: &mut OrderMatchingEngine,
    instrument_id: InstrumentId,
    action: BookAction,
    size: &str,
    sequence: u64,
) {
    let delta = OrderBookDeltaTestBuilder::new(instrument_id)
        .book_action(action)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("100.00"),
            Quantity::from(size),
            0,
        ))
        .sequence(sequence)
        .ts_event(UnixNanos::from(sequence))
        .ts_init(UnixNanos::from(sequence))
        .build();
    engine.process_order_book_delta(&delta).unwrap();
}

#[rstest]
fn test_l2_queue_position_level_delete_clears_queue(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // In L2 books a DELETE removes the whole price level, so the queue
    // clears and the next trade through fills us.
    let (mut engine, _cache, handler) = get_l2_queue_position_engine(instrument_eth_usdt.clone());
    let instrument_id = instrument_eth_usdt.id();

    process_l2_ask_level_delta(&mut engine, instrument_id, BookAction::Add, "10.000", 1);

    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);

    process_l2_ask_level_delta(&mut engine, instrument_id, BookAction::Delete, "10.000", 2);

    process_buyer_trade(&mut engine, instrument_id, "5.000", "1", 3);
    assert_eq!(get_fill_quantities(&handler), vec![Quantity::from("5.000")]);
}

#[rstest]
fn test_l2_queue_position_update_caps_queue(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // In L2 books an UPDATE sets the level's displayed size, capping the
    // quantity ahead.
    let (mut engine, _cache, handler) = get_l2_queue_position_engine(instrument_eth_usdt.clone());
    let instrument_id = instrument_eth_usdt.id();

    process_l2_ask_level_delta(&mut engine, instrument_id, BookAction::Add, "10.000", 1);

    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);

    // Level shrinks to 4: queue capped 10 -> 4
    process_l2_ask_level_delta(&mut engine, instrument_id, BookAction::Update, "4.000", 2);

    process_buyer_trade(&mut engine, instrument_id, "4.000", "1", 3);
    assert_eq!(
        get_fill_quantities(&handler),
        Vec::<Quantity>::new(),
        "trade only consumed the capped queue, must not fill",
    );

    process_buyer_trade(&mut engine, instrument_id, "2.000", "2", 4);
    assert_eq!(get_fill_quantities(&handler), vec![Quantity::from("2.000")]);
}

#[rstest]
fn test_l3_queue_position_stranger_size_decrease_advances_queue_by_difference(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // A stranger ahead shrinking its order retains time priority: the
    // queue advances by the size difference only.
    let (mut engine, _cache, handler) = get_l3_queue_position_engine(instrument_eth_usdt.clone());
    let instrument_id = instrument_eth_usdt.id();

    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 1, "5.000", 1);
    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 2, "5.000", 2);

    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);

    // Stranger 2 shrinks 5 -> 2: queue 10 -> 7
    process_l3_ask_delta(
        &mut engine,
        instrument_id,
        BookAction::Update,
        2,
        "2.000",
        3,
    );

    process_buyer_trade(&mut engine, instrument_id, "7.000", "1", 4);
    assert_eq!(
        get_fill_quantities(&handler),
        Vec::<Quantity>::new(),
        "trade only consumed the two strangers ahead, must not fill",
    );

    process_buyer_trade(&mut engine, instrument_id, "1.000", "2", 5);
    assert_eq!(get_fill_quantities(&handler), vec![Quantity::from("1.000")]);
}

#[rstest]
fn test_l3_queue_position_stranger_size_increase_stays_ahead_with_new_size(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // A stranger ahead growing its order keeps its book FIFO slot, so the
    // queue grows by the size difference (pessimistic, consistent with the
    // book that later snapshots read).
    let (mut engine, _cache, handler) = get_l3_queue_position_engine(instrument_eth_usdt.clone());
    let instrument_id = instrument_eth_usdt.id();

    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 1, "5.000", 1);
    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 2, "5.000", 2);

    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);

    // Stranger 1 grows 5 -> 8: queue 10 -> 13
    process_l3_ask_delta(
        &mut engine,
        instrument_id,
        BookAction::Update,
        1,
        "8.000",
        3,
    );

    process_buyer_trade(&mut engine, instrument_id, "13.000", "1", 4);
    assert_eq!(
        get_fill_quantities(&handler),
        Vec::<Quantity>::new(),
        "trade only consumed the grown strangers ahead, must not fill",
    );

    process_buyer_trade(&mut engine, instrument_id, "2.000", "2", 5);
    assert_eq!(get_fill_quantities(&handler), vec![Quantity::from("2.000")]);
}

#[rstest]
fn test_l3_queue_position_exact_trade_consumes_strangers_no_fill(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // A trade exactly consuming the strangers ahead must not fill us.
    let (mut engine, _cache, handler) = get_l3_queue_position_engine(instrument_eth_usdt.clone());
    let instrument_id = instrument_eth_usdt.id();

    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 1, "5.000", 1);
    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 2, "5.000", 2);

    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);

    process_buyer_trade(&mut engine, instrument_id, "10.000", "1", 3);
    assert_eq!(get_fill_quantities(&handler), Vec::<Quantity>::new());
}

#[rstest]
fn test_l3_queue_position_overflow_trade_fills(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // A trade overflowing the queue fills us with the excess.
    let (mut engine, _cache, handler) = get_l3_queue_position_engine(instrument_eth_usdt.clone());
    let instrument_id = instrument_eth_usdt.id();

    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 1, "5.000", 1);
    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 2, "5.000", 2);

    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);

    process_buyer_trade(&mut engine, instrument_id, "15.000", "1", 3);
    assert_eq!(get_fill_quantities(&handler), vec![Quantity::from("5.000")]);
}

#[rstest]
fn test_l3_queue_position_all_strangers_cancel_then_trade_fills(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // When every stranger ahead cancels, the next trade fills us.
    let (mut engine, _cache, handler) = get_l3_queue_position_engine(instrument_eth_usdt.clone());
    let instrument_id = instrument_eth_usdt.id();

    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 1, "5.000", 1);
    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 2, "5.000", 2);

    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);

    process_l3_ask_delta(
        &mut engine,
        instrument_id,
        BookAction::Delete,
        1,
        "5.000",
        3,
    );
    process_l3_ask_delta(
        &mut engine,
        instrument_id,
        BookAction::Delete,
        2,
        "5.000",
        4,
    );

    process_buyer_trade(&mut engine, instrument_id, "5.000", "1", 5);
    assert_eq!(get_fill_quantities(&handler), vec![Quantity::from("5.000")]);
}

#[rstest]
fn test_triggered_stop_market_removed_from_matching_core_after_trade_trigger(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let ask1 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1000.00"),
            Quantity::from("10.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&ask1).unwrap();

    let ask2 = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1001.00"),
            Quantity::from("10.000"),
            2,
        ))
        .build();
    engine.process_order_book_delta(&ask2).unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-9");
    let mut stop_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1001.00"))
        .quantity(Quantity::from("5.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine.process_order(&mut stop_order, account_id);
    assert!(engine.order_exists(client_order_id));
    clear_order_event_handler_messages(&order_event_handler);

    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1001.00"),
        Quantity::from("8.000"),
        AggressorSide::Buy,
        TradeId::new("repro-1"),
        UnixNanos::from(2_u64),
        UnixNanos::from(2_u64),
    );
    engine.process_trade_tick(&trade);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert!(
        saved_messages
            .iter()
            .any(|event| matches!(event, OrderEventAny::Filled(_))),
        "Stop order should have triggered and filled",
    );
    assert!(
        !engine.order_exists(client_order_id),
        "Filled stop order should be removed from matching core"
    );
}

#[rstest]
fn test_fully_filled_limit_order_removed_from_core(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("5.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&delta).unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1501.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine.process_order(&mut limit_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert!(
        saved_messages
            .iter()
            .any(|event| matches!(event, OrderEventAny::Filled(_))),
        "Limit order should have filled immediately",
    );
    assert!(
        !engine.order_exists(client_order_id),
        "Filled limit order should be removed from matching core",
    );
    assert_eq!(
        engine.cached_filled_qty_len(),
        1,
        "cached_filled_qty should stay until the fill event closes the cached order",
    );
}

#[rstest]
fn test_closed_filled_order_purges_cached_fill_qty_after_cache_update(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("5.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&delta).unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1501.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine.process_order(&mut limit_order, account_id);
    assert_eq!(engine.cached_filled_qty_len(), 1);

    let fill_event = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .find(|event| matches!(event, OrderEventAny::Filled(_)))
        .unwrap()
        .clone();
    cache.borrow_mut().update_order(&fill_event).unwrap();

    engine.iterate(UnixNanos::from(1), AggressorSide::NoAggressor);

    assert_eq!(
        engine.cached_filled_qty_len(),
        0,
        "closed cached orders should purge filled-quantity guards without core membership",
    );

    clear_order_event_handler_messages(&order_event_handler);
    engine.fill_limit_order(client_order_id);

    assert!(
        get_order_event_handler_messages(&order_event_handler)
            .iter()
            .all(|event| !matches!(event, OrderEventAny::Filled(_))),
        "closed orders should not fill again after their cached guard is purged",
    );
}

#[rstest]
fn test_closed_filled_market_order_does_not_fill_after_cache_update(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("5.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&delta).unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine.process_order(&mut market_order, account_id);
    assert_eq!(engine.cached_filled_qty_len(), 1);

    let fill_event = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .find(|event| matches!(event, OrderEventAny::Filled(_)))
        .unwrap()
        .clone();
    cache.borrow_mut().update_order(&fill_event).unwrap();

    engine.iterate(UnixNanos::from(1), AggressorSide::NoAggressor);

    assert_eq!(
        engine.cached_filled_qty_len(),
        0,
        "closed cached market orders should purge filled-quantity guards without core membership",
    );

    clear_order_event_handler_messages(&order_event_handler);
    engine.fill_market_order(client_order_id);

    assert!(
        get_order_event_handler_messages(&order_event_handler)
            .iter()
            .all(|event| !matches!(event, OrderEventAny::Filled(_))),
        "closed market orders should not fill again after their cached guard is purged",
    );
}

#[rstest]
fn test_triggered_stop_limit_removed_from_core_after_fill(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1000.00"),
            Quantity::from("10.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&ask).unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut stop_limit = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1005.00"))
        .price(Price::from("1010.00"))
        .quantity(Quantity::from("2.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    engine.process_order(&mut stop_limit, account_id);
    assert!(engine.order_exists(client_order_id));
    clear_order_event_handler_messages(&order_event_handler);

    // Trade triggers the stop (ask crosses trigger price)
    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1005.00"),
        Quantity::from("10.000"),
        AggressorSide::Buy,
        TradeId::new("trigger-1"),
        UnixNanos::from(2_u64),
        UnixNanos::from(2_u64),
    );
    engine.process_trade_tick(&trade);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert!(
        saved_messages
            .iter()
            .any(|event| matches!(event, OrderEventAny::Filled(_))),
        "Stop limit order should have triggered and filled",
    );
    assert!(
        !engine.order_exists(client_order_id),
        "Filled stop limit order should be removed from matching core",
    );
}

#[rstest]
fn test_fully_filled_market_to_limit_not_in_core(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("5.000"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&delta).unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut mtl_order = OrderTestBuilder::new(OrderType::MarketToLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .build();

    let submitted = TestOrderEventStubs::submitted(&mtl_order, account_id);
    mtl_order.apply(submitted).unwrap();
    engine.process_order(&mut mtl_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    assert!(
        saved_messages
            .iter()
            .any(|event| matches!(event, OrderEventAny::Filled(_))),
        "MarketToLimit order should have filled",
    );
    assert!(
        !engine.order_exists(client_order_id),
        "Fully filled MarketToLimit should not rest in matching core",
    );
    assert_eq!(
        engine.cached_filled_qty_len(),
        1,
        "cached_filled_qty should stay until the fill event closes the cached order",
    );
}

#[rstest]
fn test_l1_ask_tracks_decreasing_seller_trade_prices(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // Previously the ask only monotonically increased and the restore block
    // overwrote the correct book-synced value with the stale high-water mark.

    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("990.00"),
        Price::from("1010.00"),
        Quantity::from("100.000"),
        Quantity::from("100.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);

    // Three seller trades: 1000 -> 1050 -> 900
    for (i, price_str) in ["1000.00", "1050.00", "900.00"].iter().enumerate() {
        let trade = TradeTick::new(
            instrument_eth_usdt.id(),
            Price::from(*price_str),
            Quantity::from("10.000"),
            AggressorSide::Sell,
            TradeId::new(format!("{}", i + 1)),
            UnixNanos::from((i + 1) as u64),
            UnixNanos::from((i + 1) as u64),
        );
        engine.process_trade_tick(&trade);
    }

    // Submit market BUY: should fill at 900 (latest trade), not stale 1050
    clear_order_event_handler_messages(&order_event_handler);
    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut market_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fill = saved_messages
        .iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .expect("Market BUY should have filled");

    assert_eq!(
        fill.last_px,
        Price::from("900.00"),
        "Fill price should match latest trade, not stale ask high-water mark"
    );
}

#[rstest]
fn test_l1_bid_tracks_increasing_buyer_trade_prices(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // Symmetric: L1_MBP bid must not become stale after trades at higher prices

    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("990.00"),
        Price::from("1010.00"),
        Quantity::from("100.000"),
        Quantity::from("100.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);

    // Three buyer trades: 1000 -> 950 -> 1100
    for (i, price_str) in ["1000.00", "950.00", "1100.00"].iter().enumerate() {
        let trade = TradeTick::new(
            instrument_eth_usdt.id(),
            Price::from(*price_str),
            Quantity::from("10.000"),
            AggressorSide::Buy,
            TradeId::new(format!("{}", i + 1)),
            UnixNanos::from((i + 1) as u64),
            UnixNanos::from((i + 1) as u64),
        );
        engine.process_trade_tick(&trade);
    }

    // Submit market SELL: should fill at 1100 (latest trade), not stale 950
    clear_order_event_handler_messages(&order_event_handler);
    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut market_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fill = saved_messages
        .iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .expect("Market SELL should have filled");

    assert_eq!(
        fill.last_px,
        Price::from("1100.00"),
        "Fill price should match latest trade, not stale bid low-water mark"
    );
}

#[rstest]
fn test_l1_sequential_trades_alternating_aggressors(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // Mixed aggressor sides: verify fill prices match the latest trade

    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("990.00"),
        Price::from("1010.00"),
        Quantity::from("100.000"),
        Quantity::from("100.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);

    let trades: Vec<(&str, AggressorSide)> = vec![
        ("1000.00", AggressorSide::Sell),
        ("1020.00", AggressorSide::Buy),
        ("980.00", AggressorSide::Sell),
        ("950.00", AggressorSide::Buy),
    ];

    for (i, (price_str, side)) in trades.iter().enumerate() {
        let trade = TradeTick::new(
            instrument_eth_usdt.id(),
            Price::from(*price_str),
            Quantity::from("10.000"),
            *side,
            TradeId::new(format!("{}", i + 1)),
            UnixNanos::from((i + 1) as u64),
            UnixNanos::from((i + 1) as u64),
        );
        engine.process_trade_tick(&trade);
    }

    clear_order_event_handler_messages(&order_event_handler);
    let mut buy_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut buy_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fill = saved_messages
        .iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .expect("Market BUY should have filled");

    assert_eq!(
        fill.last_px,
        Price::from("950.00"),
        "BUY fill price should match latest trade price"
    );
}

#[rstest]
fn test_l1_trade_only_no_initial_quote_ask_tracks_price(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // The exact scenario from the bug report: trade-only data with no quotes.
    // With the BestPriceFillModel the fill price comes from core.bid/core.ask
    // via a synthetic L2 book, so stale core values produce wrong fill prices.

    let fill_model = FillModelAny::BestPrice(BestPriceFillModel::new(1.0, 0.0, None).unwrap());
    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        ..Default::default()
    };
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        fill_model.into(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache.clone(),
        config,
    );
    let mut engine = CachingEngine { engine, cache };

    // No quote: only trade ticks, seller trades at 100 -> 105 -> 90
    for (i, price_str) in ["100.00", "105.00", "90.00"].iter().enumerate() {
        let trade = TradeTick::new(
            instrument_eth_usdt.id(),
            Price::from(*price_str),
            Quantity::from("10.000"),
            AggressorSide::Sell,
            TradeId::new(format!("{}", i + 1)),
            UnixNanos::from((i + 1) as u64),
            UnixNanos::from((i + 1) as u64),
        );
        engine.process_trade_tick(&trade);
    }

    clear_order_event_handler_messages(&order_event_handler);
    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut market_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fill = saved_messages
        .iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .expect("Market BUY should have filled");

    assert_eq!(
        fill.last_px,
        Price::from("90.00"),
        "BestPriceFillModel should use latest trade price, not stale ask"
    );
}

#[rstest]
#[case::sell_prints_against_buy_limit(OrderSide::Buy, AggressorSide::Sell, ["1010.00", "995.00", "1025.00"])]
#[case::buy_prints_against_sell_limit(OrderSide::Sell, AggressorSide::Buy, ["990.00", "1005.00", "975.00"])]
fn test_l1_trade_passive_side_does_not_match_previous_trade_price(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] side: OrderSide,
    #[case] aggressor: AggressorSide,
    #[case] prices: [&str; 3],
    #[values(false, true)] with_quote: bool,
    #[values(false, true)] liquidity_consumption: bool,
) {
    // The second trade crosses the limit and fills one lot. The third trade is
    // on the far side of the limit, so it must not fill the order again at the
    // second trade's price. With a quote the passive side comes from the quote.
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(Rc::clone(&cache));
    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        liquidity_consumption,
        ..Default::default()
    };
    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(cache),
        Some(AccountType::Margin),
        Some(config),
    );

    if with_quote {
        engine.process_quote_tick(&QuoteTick::new(
            instrument_eth_usdt.id(),
            Price::from("990.00"),
            Price::from("1010.00"),
            Quantity::from("100.000"),
            Quantity::from("100.000"),
            UnixNanos::default(),
            UnixNanos::default(),
        ));
    }

    let trade = |i: usize| {
        TradeTick::new(
            instrument_eth_usdt.id(),
            Price::from(prices[i]),
            Quantity::from("1.000"),
            aggressor,
            TradeId::new(format!("{}", i + 1)),
            UnixNanos::from((i + 1) as u64),
            UnixNanos::from((i + 1) as u64),
        )
    };

    engine.process_trade_tick(&trade(0));

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .price(Price::from("1000.00"))
        .quantity(Quantity::from("3.000"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&handler);

    engine.process_trade_tick(&trade(1));
    engine.process_trade_tick(&trade(2));

    let fills: Vec<(Price, Quantity)> = get_order_event_handler_messages(&handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(f) => Some((f.last_px, f.last_qty)),
            _ => None,
        })
        .collect();

    assert_eq!(
        fills,
        vec![(Price::from("1000.00"), Quantity::from("1.000"))]
    );
}

#[rstest]
#[case::buy_inside_spread(OrderSide::Buy, "1500.50")]
#[case::buy_at_bid(OrderSide::Buy, "1500.00")]
#[case::sell_inside_spread(OrderSide::Sell, "1500.50")]
#[case::sell_at_ask(OrderSide::Sell, "1501.00")]
fn test_best_price_fill_model_fills_limit_at_or_inside_spread(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] side: OrderSide,
    #[case] limit_price: &str,
) {
    let fill_model = FillModelAny::BestPrice(BestPriceFillModel::new(1.0, 0.0, None).unwrap());
    let cache = Rc::new(RefCell::new(Cache::default()));

    let engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        fill_model.into(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );
    let mut engine = CachingEngine { engine, cache };

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1500.00"),
        Price::from("1501.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .price(Price::from(limit_price))
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);

    engine.process_quote_tick(&quote);

    let fills: Vec<(Price, Quantity)> = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(f) => Some((f.last_px, f.last_qty)),
            _ => None,
        })
        .collect();

    assert_eq!(
        fills,
        vec![(Price::from(limit_price), Quantity::from("1.000"))]
    );
}

#[rstest]
fn test_l1_no_aggressor_trades_track_price(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // NoAggressor trades (common in some data feeds) must also track price

    let config = OrderMatchingEngineConfig {
        trade_execution: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("990.00"),
        Price::from("1010.00"),
        Quantity::from("100.000"),
        Quantity::from("100.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);

    for (i, price_str) in ["1000.00", "1050.00", "900.00"].iter().enumerate() {
        let trade = TradeTick::new(
            instrument_eth_usdt.id(),
            Price::from(*price_str),
            Quantity::from("10.000"),
            AggressorSide::NoAggressor,
            TradeId::new(format!("{}", i + 1)),
            UnixNanos::from((i + 1) as u64),
            UnixNanos::from((i + 1) as u64),
        );
        engine.process_trade_tick(&trade);
    }

    clear_order_event_handler_messages(&order_event_handler);
    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut market_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fill = saved_messages
        .iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .expect("Market BUY should have filled");

    assert_eq!(
        fill.last_px,
        Price::from("900.00"),
        "NoAggressor trades should track price like other aggressor sides"
    );
}

#[rstest]
fn test_stale_trade_tick_does_not_mutate_book(instrument_eth_usdt: InstrumentAny) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache,
        OrderMatchingEngineConfig {
            trade_execution: true,
            ..Default::default()
        },
    );

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1000.00"),
        Price::from("1000.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_quote_tick(&quote);

    let stale_trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1100.00"),
        Quantity::from("1.000"),
        AggressorSide::Buy,
        TradeId::new("1"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_trade_tick(&stale_trade);

    assert_eq!(engine.best_bid_price(), Some(Price::from("1000.00")));
    assert_eq!(engine.best_ask_price(), Some(Price::from("1000.00")));
}

#[rstest]
fn test_stale_quote_tick_does_not_mutate_book(instrument_eth_usdt: InstrumentAny) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache,
        OrderMatchingEngineConfig::default(),
    );

    let trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1000.00"),
        Quantity::from("1.000"),
        AggressorSide::Buy,
        TradeId::new("1"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_trade_tick(&trade);

    let stale_quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1100.00"),
        Price::from("1200.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_quote_tick(&stale_quote);

    assert_eq!(engine.best_bid_price(), Some(Price::from("1000.00")));
    assert_eq!(engine.best_ask_price(), Some(Price::from("1000.00")));
}

// A non-crossing modify must keep the core's `RestingOrder` snapshot in sync
// so a later quote fills at the new price.
#[rstest]
fn test_modify_then_iterate_fills_at_new_limit_price(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    // Ask far above the BUY limit so neither submit nor modify cross
    let initial_ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("110.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&initial_ask).unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("99.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(limit_order.clone(), None, None, false)
        .unwrap();
    engine_l2.process_order(&mut limit_order, account_id);

    // Modify to 100.00; still below ask 110, so does not cross at modify time
    let modified_limit_price = Price::from("100.00");
    let modify_order_command = ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        client_order_id,
        Some(VenueOrderId::from("V1")),
        None,
        Some(modified_limit_price),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
    );
    let pending = Rc::new(RefCell::new(Vec::new()));
    if deferred {
        let pending_handler = pending.clone();
        engine_l2.set_event_handler(Rc::new(move |event| {
            pending_handler.borrow_mut().push(event);
        }));
    }
    engine_l2.process_modify(&modify_order_command, account_id);

    if deferred {
        assert_eq!(
            cache.borrow().order(&client_order_id).unwrap().price(),
            Some(Price::from("99.00"))
        );
    }

    for event in pending.borrow_mut().drain(..) {
        msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), event);
    }
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().price(),
        Some(modified_limit_price)
    );
    engine_l2.set_event_handler(Rc::new(|event| {
        msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), event);
    }));

    // Drop ask to 99.50: above the stale 99.00 but below the new 100.00
    let crossing_ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("99.50"),
            Quantity::from("1.000"),
            2,
        ))
        .build();
    engine_l2.process_order_book_delta(&crossing_ask).unwrap();

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let event_types: Vec<OrderEventType> = saved_messages.iter().map(|e| e.event_type()).collect();
    assert!(
        event_types.contains(&OrderEventType::Filled),
        "expected fill at the modified limit price, was events {event_types:?}",
    );

    let fill = saved_messages
        .iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .expect("OrderFilled event present");
    assert_eq!(fill.client_order_id, client_order_id);
    // Fill at the limit price (resting MAKER); the parity point is that any
    // fill happens (stale 99.00 snapshot would not cross ask 99.50)
    assert_eq!(fill.last_px, Price::from("100.00"));
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
}

// Trailing recompute that yields no new prices must not dispatch a
// duplicate `OrderUpdated`; the `unchanged` guard handles this.
// Uses the cache-applying handler so each event mutates the cached order.
#[rstest]
fn test_trailing_stop_no_recompute_skips_resync(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, Some(cache), None, None);

    // Quote-driven trailing recompute uses ask for BUY trailing stops
    let initial_ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&initial_ask).unwrap();
    let initial_bid = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("1499.00"),
            Quantity::from("1.000"),
            2,
        ))
        .build();
    engine_l2.process_order_book_delta(&initial_bid).unwrap();

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut trailing = OrderTestBuilder::new(OrderType::TrailingStopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::from("1505.00"))
        .trigger_type(TriggerType::BidAsk)
        .trailing_offset(dec!(1))
        .trailing_offset_type(TrailingOffsetType::Price)
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut trailing, account_id);

    // Add better ask at 1490; trailing recompute lowers trigger to 1491
    let new_ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1490.00"),
            Quantity::from("1.000"),
            3,
        ))
        .build();
    engine_l2.process_order_book_delta(&new_ask).unwrap();

    // Sanity: recompute emitted at least one OrderUpdated
    let after_recompute = get_order_event_handler_messages(&order_event_handler);
    let updated_after_recompute = after_recompute
        .iter()
        .filter(|e| matches!(e, OrderEventAny::Updated(_)))
        .count();
    assert!(
        updated_after_recompute >= 1,
        "trailing recompute should dispatch at least one OrderUpdated, was {updated_after_recompute}",
    );
    let stop_after_recompute = engine_l2
        .get_core()
        .get_order(client_order_id)
        .copied()
        .expect("trailing stop should still be in the core");

    clear_order_event_handler_messages(&order_event_handler);

    // Add a sell at 1495 above best_ask 1490; best_ask is unchanged, so
    // the trailing recompute returns (None, None) and dispatches nothing
    let no_change_ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1495.00"),
            Quantity::from("1.000"),
            4,
        ))
        .build();
    engine_l2.process_order_book_delta(&no_change_ask).unwrap();

    let after_no_change = get_order_event_handler_messages(&order_event_handler);
    assert!(
        !after_no_change
            .iter()
            .any(|e| matches!(e, OrderEventAny::Updated(_))),
        "no-recompute quote must not dispatch OrderUpdated, was {after_no_change:?}",
    );
    let stop_after_no_change = engine_l2
        .get_core()
        .get_order(client_order_id)
        .copied()
        .expect("trailing stop should still be in the core");
    assert_eq!(
        stop_after_recompute, stop_after_no_change,
        "core RestingOrder should be byte-identical when nothing changed",
    );
}

// GTD expiry and trail recompute must fire in the same `iterate` call.
#[rstest]
fn test_gtd_expiry_and_trailing_recompute_in_same_iterate(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        support_gtd_orders: true,
        ..Default::default()
    };
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let initial_ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&initial_ask).unwrap();
    let initial_bid = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("1485.00"),
            Quantity::from("1.000"),
            2,
        ))
        .build();
    engine_l2.process_order_book_delta(&initial_bid).unwrap();

    let expire_ns: u64 = 1_500_000_000_000_000_000;

    let gtd_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut gtd_limit = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1490.00"))
        .quantity(Quantity::from("1.000"))
        .time_in_force(TimeInForce::Gtd)
        .expire_time(UnixNanos::from(expire_ns))
        .client_order_id(gtd_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut gtd_limit, account_id);

    let trail_id = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut trailing = OrderTestBuilder::new(OrderType::TrailingStopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::from("1510.00"))
        .trigger_type(TriggerType::BidAsk)
        .trailing_offset(dec!(5))
        .trailing_offset_type(TrailingOffsetType::Price)
        .client_order_id(trail_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut trailing, account_id);

    clear_order_event_handler_messages(&order_event_handler);

    // Better ask at the GTD expire timestamp triggers iterate at the boundary
    let new_ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1495.00"),
            Quantity::from("1.000"),
            3,
        ))
        .ts_init(UnixNanos::from(expire_ns))
        .build();
    engine_l2.process_order_book_delta(&new_ask).unwrap();

    let saved = get_order_event_handler_messages(&order_event_handler);

    let expired = saved
        .iter()
        .find(|e| matches!(e, OrderEventAny::Expired(ev) if ev.client_order_id == gtd_id));
    assert!(
        expired.is_some(),
        "GTD limit should expire at boundary tick within the per-order loop",
    );

    let trail_update = saved.iter().rev().find_map(|e| match e {
        OrderEventAny::Updated(ev) if ev.client_order_id == trail_id => Some(ev),
        _ => None,
    });
    let upd = trail_update
        .expect("Trailing-stop should emit OrderUpdated in the same iterate as the GTD expiry");
    assert_eq!(
        upd.trigger_price.unwrap(),
        Price::from("1500.00"),
        "Inline trail recompute must use ask(1495) + offset(5)",
    );
}

// When a Maker fill closes the only resting order, the per-order loop has
// nothing eligible for the inline restore; the end-of-iterate fallback must
// pull `core.last` back so the fill override doesn't leak.
#[rstest]
#[case::single(Quantity::from("1.000"), vec!["1480.00"])]
#[case::multiple(Quantity::from("2.000"), vec!["1480.00", "1485.00"])]
fn test_fallback_target_restore_preserves_core_last_after_maker_fill(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    #[case] quantity: Quantity,
    #[case] ask_prices: Vec<&str>,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    // Seed `core.last` via a trade tick (quote ticks don't set last)
    let seed_trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1500.00"),
        Quantity::from("1.000"),
        AggressorSide::Buy,
        TradeId::from("seed"),
        UnixNanos::from(1_u64),
        UnixNanos::from(1_u64),
    );
    engine_l2.process_trade_tick(&seed_trade);

    let pre_fill_last = engine_l2
        .get_core()
        .last
        .expect("trade tick should seed core.last");
    assert_eq!(pre_fill_last, Price::from("1500.00"));

    let limit_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1490.00"))
        .quantity(quantity)
        .client_order_id(limit_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut limit, account_id);

    clear_order_event_handler_messages(&order_event_handler);

    let deltas = ask_prices
        .iter()
        .enumerate()
        .map(|(index, price)| {
            OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
                .book_action(BookAction::Add)
                .book_order(BookOrder::new(
                    OrderSide::Sell,
                    Price::from(*price),
                    Quantity::from("1.000"),
                    index as u64 + 2,
                ))
                .build()
        })
        .collect();

    engine_l2
        .process_order_book_deltas(&OrderBookDeltas::new(instrument_eth_usdt.id(), deltas))
        .unwrap();

    let fills: Vec<_> = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(event) => Some((
                event.client_order_id,
                event.last_px,
                event.last_qty,
                event.liquidity_side,
            )),
            _ => None,
        })
        .collect();

    assert_eq!(
        fills,
        vec![
            (
                limit_id,
                Price::from("1490.00"),
                Quantity::from("1.000"),
                LiquiditySide::Maker,
            );
            ask_prices.len()
        ]
    );

    assert_eq!(
        engine_l2.get_core().last,
        Some(pre_fill_last),
        "fallback restore should return core.last to the pre-fill value",
    );
}

// A trailing-stop visited after a Maker-trigger fill in the same per-order
// loop must recompute against the mutated `core.last`, not the pre-fill
// value.
#[rstest]
fn test_trailing_stop_recompute_after_maker_fill_uses_mutated_core(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let mut engine_l2 =
        get_order_matching_engine_l2(instrument_eth_usdt.clone(), None, None, None, None);

    // Seed `core.last` so the Maker fill saves a non-trivial `target_last`.
    let seed_trade = TradeTick::new(
        instrument_eth_usdt.id(),
        Price::from("1500.00"),
        Quantity::from("1.000"),
        AggressorSide::Buy,
        TradeId::from("seed"),
        UnixNanos::from(1_u64),
        UnixNanos::from(1_u64),
    );
    engine_l2.process_trade_tick(&seed_trade);

    let limit_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1490.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(limit_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut limit, account_id);

    let trail_id = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut trail = OrderTestBuilder::new(OrderType::TrailingStopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::from("1485.00"))
        .trigger_type(TriggerType::LastPrice)
        .trailing_offset(dec!(3))
        .trailing_offset_type(TrailingOffsetType::Price)
        .client_order_id(trail_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut trail, account_id);

    clear_order_event_handler_messages(&order_event_handler);

    // Maker fill on the BUY at 1490 mutates `core.last` to 1490; the trail
    // SELL is visited next and recomputes against the mutated last.
    // Expected new trigger: 1490 - 3 = 1487.
    let crossing = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1480.00"),
            Quantity::from("1.000"),
            2,
        ))
        .build();
    engine_l2.process_order_book_delta(&crossing).unwrap();

    let saved = get_order_event_handler_messages(&order_event_handler);

    let trail_update = saved
        .iter()
        .rev()
        .find_map(|e| match e {
            OrderEventAny::Updated(ev) if ev.client_order_id == trail_id => Some(ev),
            _ => None,
        })
        .expect("trailing-stop should recompute trigger after the Maker fill");
    assert_eq!(
        trail_update.trigger_price.unwrap(),
        Price::from("1487.00"),
        "trail recompute must use mutated `core.last` (1490) minus offset(3)",
    );
}

#[rstest]
fn test_update_instrument_rejects_mismatched_instrument_id(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    for (order_side, price, quantity, order_id) in [
        (OrderSide::Buy, "999.00", "2.000", 1),
        (OrderSide::Sell, "1001.00", "3.000", 2),
    ] {
        let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                order_side,
                Price::from(price),
                Quantity::from(quantity),
                order_id,
            ))
            .build();
        engine.process_order_book_delta(&delta).unwrap();
    }

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("990.00"))
        .quantity(Quantity::from("4.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut limit_order, account_id);

    let instrument_before = (
        engine.instrument.id(),
        engine.instrument.price_precision(),
        engine.instrument.price_increment(),
        engine.instrument.size_precision(),
        engine.instrument.size_increment(),
        engine.get_core().price_increment,
    );

    let book_before = (
        engine.best_bid_price(),
        engine.get_book().best_bid_size(),
        engine.best_ask_price(),
        engine.get_book().best_ask_size(),
        engine.get_book().sequence,
    );

    let orders_before = engine.get_open_orders();
    clear_order_event_handler_messages(&order_event_handler);

    let mismatched_instrument = InstrumentAny::IndexInstrument(index_instrument_spx());
    let error = engine.update_instrument(mismatched_instrument).unwrap_err();

    assert_eq!(
        error.to_string(),
        "Cannot update instrument ETHUSDT-PERP.BINANCE with SPX.INDEX"
    );
    assert_eq!(
        (
            engine.instrument.id(),
            engine.instrument.price_precision(),
            engine.instrument.price_increment(),
            engine.instrument.size_precision(),
            engine.instrument.size_increment(),
            engine.get_core().price_increment,
        ),
        instrument_before
    );
    assert_eq!(
        (
            engine.best_bid_price(),
            engine.get_book().best_bid_size(),
            engine.best_ask_price(),
            engine.get_book().best_ask_size(),
            engine.get_book().sequence,
        ),
        book_before
    );
    assert_eq!(engine.get_open_orders(), orders_before);
    assert!(engine.order_exists(client_order_id));
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Accepted
    );
    assert!(get_order_event_handler_messages(&order_event_handler).is_empty());
}

#[rstest]
fn test_update_instrument_resets_market_state(instrument_eth_usdt: InstrumentAny) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache,
        OrderMatchingEngineConfig::default(),
    );

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1000.00"),
        Price::from("1001.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_quote_tick(&quote);

    let updated_instrument = match instrument_eth_usdt {
        InstrumentAny::CryptoPerpetual(mut crypto_perp) => {
            crypto_perp.price_precision = 3;
            crypto_perp.price_increment = Price::from("0.001");
            InstrumentAny::CryptoPerpetual(crypto_perp)
        }
        _ => panic!("Test fixture expected CryptoPerpetual instrument"),
    };

    engine.update_instrument(updated_instrument).unwrap();

    assert!(engine.best_bid_price().is_none());
    assert!(engine.best_ask_price().is_none());
    assert_eq!(engine.get_core().price_increment, Price::from("0.001"));
}

#[rstest]
fn test_update_instrument_without_precision_change_keeps_market_state(
    instrument_eth_usdt: InstrumentAny,
) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache,
        OrderMatchingEngineConfig::default(),
    );

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1000.00"),
        Price::from("1001.00"),
        Quantity::from("1.000"),
        Quantity::from("1.000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_quote_tick(&quote);

    let best_bid_before = engine.best_bid_price();
    let best_ask_before = engine.best_ask_price();
    let increment_before = engine.get_core().price_increment;

    let updated_instrument = match instrument_eth_usdt {
        InstrumentAny::CryptoPerpetual(mut crypto_perp) => {
            crypto_perp.ts_event = UnixNanos::from(3);
            InstrumentAny::CryptoPerpetual(crypto_perp)
        }
        _ => panic!("Test fixture expected CryptoPerpetual instrument"),
    };

    engine.update_instrument(updated_instrument).unwrap();

    assert_eq!(engine.best_bid_price(), best_bid_before);
    assert_eq!(engine.best_ask_price(), best_ask_before);
    assert_eq!(engine.get_core().price_increment, increment_before);
}

#[rstest]
fn test_update_instrument_normalizes_tick_compatible_resting_order_fill(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine =
        get_order_matching_engine(instrument_eth_usdt.clone(), None, Some(cache), None, None);

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1000.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut limit_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    let updated_instrument = crypto_perpetual_with_price_precision(instrument_eth_usdt, 3, "0.001");
    engine
        .update_instrument(updated_instrument.clone())
        .unwrap();

    let trade = TradeTick::new(
        updated_instrument.id(),
        Price::from("999.000"),
        Quantity::from("10.000"),
        AggressorSide::Sell,
        TradeId::new("1"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_trade_tick(&trade);

    let filled_events: Vec<_> = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(filled) => Some(filled.clone()),
            _ => None,
        })
        .collect();

    assert_eq!(filled_events.len(), 1);
    assert_eq!(filled_events[0].client_order_id, client_order_id);
    assert_eq!(filled_events[0].last_px, Price::from("1000.000"));
    assert_eq!(filled_events[0].last_qty, Quantity::from("1.000"));
}

#[rstest]
fn test_update_instrument_removes_incompatible_resting_order_from_core(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    let initial_instrument = crypto_perpetual_with_price_precision(instrument_eth_usdt, 3, "0.001");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine(
        initial_instrument.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(initial_instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1000.005"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut limit_order, account_id);
    assert!(engine.order_exists(client_order_id));
    clear_order_event_handler_messages(&order_event_handler);

    let updated_instrument = crypto_perpetual_with_price_precision(initial_instrument, 2, "0.01");
    engine.update_instrument(updated_instrument).unwrap();

    assert!(!engine.order_exists(client_order_id));
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Canceled
    );
    assert!(
        get_order_event_handler_messages(&order_event_handler)
            .iter()
            .any(|event| matches!(event, OrderEventAny::Canceled(canceled) if canceled.client_order_id == client_order_id))
    );
}

#[rstest]
fn test_update_instrument_cancels_tick_incompatible_resting_order(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    let initial_instrument = crypto_perpetual_with_price_precision(instrument_eth_usdt, 3, "0.001");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine(
        initial_instrument.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(initial_instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1000.005"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut limit_order, account_id);
    assert!(engine.order_exists(client_order_id));
    clear_order_event_handler_messages(&order_event_handler);

    let updated_instrument = crypto_perpetual_with_price_precision(initial_instrument, 3, "0.01");
    engine.update_instrument(updated_instrument).unwrap();

    assert!(!engine.order_exists(client_order_id));
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Canceled
    );
    assert!(
        get_order_event_handler_messages(&order_event_handler)
            .iter()
            .any(|event| matches!(event, OrderEventAny::Canceled(canceled) if canceled.client_order_id == client_order_id))
    );
}

#[rstest]
fn test_update_instrument_cancels_quantity_incompatible_resting_order(
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    let mut limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1000.00"))
        .quantity(Quantity::from("1.001"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut limit_order, account_id);
    assert!(engine.order_exists(client_order_id));
    clear_order_event_handler_messages(&order_event_handler);

    let updated_instrument = crypto_perpetual_with_size_precision(instrument_eth_usdt, 2, "0.01");
    engine.update_instrument(updated_instrument).unwrap();

    assert!(!engine.order_exists(client_order_id));
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Canceled
    );
    assert!(
        get_order_event_handler_messages(&order_event_handler)
            .iter()
            .any(|event| matches!(event, OrderEventAny::Canceled(canceled) if canceled.client_order_id == client_order_id))
    );
}

#[rstest]
fn test_process_bar_drops_precision_mismatch_after_instrument_update(
    instrument_eth_usdt: InstrumentAny,
) {
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let updated_instrument = crypto_perpetual_with_price_precision(instrument_eth_usdt, 3, "0.001");
    engine.update_instrument(updated_instrument).unwrap();

    let bar_type = BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL");
    let stale_bar = Bar {
        bar_type,
        open: Price::from("1000.00"),
        high: Price::from("1001.00"),
        low: Price::from("999.00"),
        close: Price::from("1000.50"),
        volume: Quantity::from("100.000"),
        ts_event: UnixNanos::from(1),
        ts_init: UnixNanos::from(1),
    };

    engine.process_bar(&stale_bar);

    assert!(engine.get_core().last.is_none());
}

fn option_contract(
    underlying_id: InstrumentId,
    venue: &str,
    expiration_ns: UnixNanos,
    kind: OptionKind,
    settlement_type: SettlementType,
) -> OptionContract {
    let underlying = underlying_id.symbol.as_str();

    let symbol = match kind {
        OptionKind::Call => format!("{underlying}211217C00150000"),
        OptionKind::Put => format!("{underlying}211217P00150000"),
    };
    OptionContract::builder()
        .instrument_id(InstrumentId::from(format!("{symbol}.{venue}").as_str()))
        .raw_symbol(Symbol::from(symbol.as_str()))
        .asset_class(AssetClass::Equity)
        .exchange(Ustr::from(venue))
        .underlying(Ustr::from(underlying))
        .underlying_instrument_id(underlying_id)
        .settlement_type(settlement_type)
        .option_kind(kind)
        .strike_price(Price::from("149.00"))
        .quote_currency(Currency::USD())
        .settlement_currency(Currency::USD())
        .strike_currency(Currency::USD())
        .activation_ns(UnixNanos::from(0))
        .expiration_ns(expiration_ns)
        .price_precision(2)
        .price_increment(Price::from("0.01"))
        .multiplier(Quantity::from(1))
        .lot_size(Quantity::from(1))
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap()
}

fn crypto_option_call_btc(venue: &str, expiration_ns: UnixNanos, strike: Price) -> CryptoOption {
    CryptoOption::builder()
        .instrument_id(InstrumentId::from(format!("BTC-OPT-CALL.{venue}").as_str()))
        .raw_symbol(Symbol::from("BTC-OPT-CALL"))
        .underlying(Currency::from("BTC"))
        .underlying_instrument_id(underlying_index_btc(venue).id)
        .settlement_type(SettlementType::Cash)
        .quote_currency(Currency::USD())
        .strike_currency(Currency::from("USD"))
        .settlement_currency(Currency::USD())
        .is_inverse(false)
        .option_kind(OptionKind::Call)
        .strike_price(strike)
        .activation_ns(UnixNanos::from(0))
        .expiration_ns(expiration_ns)
        .price_precision(2)
        .size_precision(1)
        .price_increment(Price::from("0.01"))
        .size_increment(Quantity::from("0.1"))
        .multiplier(Quantity::from(1))
        .lot_size(Quantity::from(1))
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap()
}

fn underlying_index(venue: &str) -> IndexInstrument {
    IndexInstrument {
        id: InstrumentId::from(format!("SPX.{venue}").as_str()),
        ..index_instrument_spx()
    }
}

fn underlying_index_btc(venue: &str) -> IndexInstrument {
    IndexInstrument::builder()
        .instrument_id(InstrumentId::from(format!("BTC.{venue}").as_str()))
        .raw_symbol(Symbol::from("BTC"))
        .currency(Currency::USD())
        .price_precision(2)
        .size_precision(0)
        .price_increment(Price::from("0.01"))
        .size_increment(Quantity::from(1))
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap()
}

fn underlying_equity(venue: &str) -> Equity {
    Equity {
        id: InstrumentId::from(format!("AAPL.{venue}").as_str()),
        ..equity_aapl()
    }
}

fn open_long_option_position(
    cache: &Rc<RefCell<Cache>>,
    instrument: &InstrumentAny,
    account_id: AccountId,
    quantity: Quantity,
    open_price: Price,
) -> Position {
    open_long_option_position_with_ids(
        cache,
        instrument,
        account_id,
        quantity,
        open_price,
        ClientOrderId::from("OPT-OPEN-1"),
        VenueOrderId::from("OPT-OPEN-1"),
        PositionId::from("P-OPT-1"),
        TradeId::from("OPT-OPEN-1"),
    )
}

#[allow(clippy::too_many_arguments)]
fn open_long_option_position_with_ids(
    cache: &Rc<RefCell<Cache>>,
    instrument: &InstrumentAny,
    account_id: AccountId,
    quantity: Quantity,
    open_price: Price,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    position_id: PositionId,
    trade_id: TradeId,
) -> Position {
    let trader_id = TraderId::from("TRADER-001");
    let strategy_id = StrategyId::from("S-001");

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(quantity)
        .client_order_id(client_order_id)
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_order(order, Some(position_id), None, false)
        .unwrap();

    let fill = build_order_filled(
        trader_id,
        strategy_id,
        instrument.id(),
        client_order_id,
        venue_order_id,
        account_id,
        trade_id,
        OrderSide::Buy,
        OrderType::Market,
        quantity,
        open_price,
        instrument.quote_currency(),
        LiquiditySide::Taker,
        Some(position_id),
        Some(Money::new(0.0, instrument.quote_currency())),
    );

    let position = Position::new(instrument, fill);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    position
}

fn settlement_client_order_id(cache: &Rc<RefCell<Cache>>, tag: &str) -> ClientOrderId {
    cache
        .borrow()
        .orders(None, None, None, None, None)
        .into_iter()
        .find_map(|order| {
            order
                .tags()
                .is_some_and(|tags| tags.iter().any(|value| value == tag))
                .then(|| order.client_order_id())
        })
        .unwrap_or_else(|| panic!("Expected settlement order with tag {tag}"))
}

fn assert_full_width_independent_settlement_ids(
    events: &[OrderEventAny],
    client_order_id: ClientOrderId,
    venue: &str,
) -> [String; 3] {
    let accepted = events
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Accepted(accepted) if accepted.client_order_id == client_order_id => {
                Some(accepted)
            }
            _ => None,
        })
        .expect("Expected settlement acceptance");
    let fill = events
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id == client_order_id => Some(fill),
            _ => None,
        })
        .expect("Expected settlement fill");

    let prefix = format!("EXPIRATION-{venue}-");
    let client_uuid = client_order_id
        .as_str()
        .strip_prefix(&prefix)
        .expect("Client order ID must have the expiration prefix");
    let venue_uuid = accepted
        .venue_order_id
        .as_str()
        .strip_prefix(&prefix)
        .expect("Venue order ID must have the expiration prefix");
    Uuid::parse_str(client_uuid).expect("Client order ID suffix must be a full UUID");
    Uuid::parse_str(venue_uuid).expect("Venue order ID suffix must be a full UUID");
    Uuid::parse_str(fill.trade_id.as_str()).expect("Trade ID must be a full UUID");
    assert_ne!(
        client_uuid, venue_uuid,
        "Client and venue order IDs must be independent",
    );
    assert_ne!(
        client_uuid,
        fill.trade_id.as_str(),
        "Client order and trade IDs must be independent",
    );
    assert_ne!(
        venue_uuid,
        fill.trade_id.as_str(),
        "Venue order and trade IDs must be independent",
    );
    [
        client_uuid.to_string(),
        venue_uuid.to_string(),
        fill.trade_id.to_string(),
    ]
}

#[rstest]
#[case::inline(false, false)]
#[case::timer(true, true)]
#[case::later_tick(true, false)]
fn test_option_cash_settlement_at_intrinsic_value(
    account_id: AccountId,
    #[case] defer_option_settlement: bool,
    #[case] expiry_timer: bool,
    #[values(false, true)] submit_at_expiration: bool,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let venue = "OPRA";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let option = InstrumentAny::OptionContract(option_contract(
        InstrumentId::from("SPX.OPRA"),
        venue,
        expiration_ns,
        OptionKind::Call,
        SettlementType::Cash,
    ));
    let underlying = InstrumentAny::IndexInstrument(underlying_index(venue));

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_instrument(underlying.clone())
        .unwrap();

    // ITM call: spot 160 > strike 149 -> cash payout 11.00
    cache
        .borrow_mut()
        .add_index_price(IndexPriceUpdate::new(
            underlying.id(),
            Price::from("160.00"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();

    let position = open_long_option_position(
        &cache,
        &option,
        account_id,
        Quantity::from(1),
        Price::from("5.00"),
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(expiration_ns);

    let engine = OrderMatchingEngine::new(
        option.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig {
            defer_option_settlement,
            ..Default::default()
        },
    );

    let mut engine = CachingEngine {
        engine,
        cache: cache.clone(),
    };

    let expired_order_id = ClientOrderId::from("OPT-EXPIRED-1");

    if submit_at_expiration {
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(option.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from(1))
            .client_order_id(expired_order_id)
            .submit(true)
            .build();
        engine.process_order(&mut order, account_id);
    } else {
        engine.iterate(expiration_ns, AggressorSide::NoAggressor);
    }

    assert_eq!(engine.is_expiration_processed(), !defer_option_settlement);

    if defer_option_settlement {
        let events = get_order_event_handler_messages(&order_event_handler);
        assert_eq!(events.len(), if submit_at_expiration { 2 } else { 1 });

        let OrderEventAny::Canceled(canceled) = &events[0] else {
            panic!("Expected the opening order cancellation, received {events:?}");
        };

        assert_eq!(canceled.client_order_id, ClientOrderId::from("OPT-OPEN-1"));

        if submit_at_expiration {
            let OrderEventAny::Rejected(rejected) = &events[1] else {
                panic!("Expected the expired order rejection, received {events:?}");
            };

            assert_eq!(rejected.client_order_id, expired_order_id);
            assert_eq!(
                rejected.reason,
                Ustr::from(
                    "Contract SPX211217C00150000.OPRA has expired and is pending resolution"
                )
            );
        }

        if expiry_timer {
            engine.process_instrument_expiration(expiration_ns);
        } else {
            engine.iterate(
                UnixNanos::from(expiration_ns.as_u64() + 1),
                AggressorSide::NoAggressor,
            );
        }
    }

    let events = get_order_event_handler_messages(&order_event_handler);
    let client_order_id = settlement_client_order_id(&cache, &format!("EXPIRATION_{venue}_CASH"));
    assert_full_width_independent_settlement_ids(&events, client_order_id, venue);
    let fills: Vec<OrderFilled> = events
        .into_iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();

    let settlement_fill = fills
        .iter()
        .find(|f| f.client_order_id == client_order_id)
        .expect("Expected cash settlement fill");

    assert_eq!(settlement_fill.instrument_id, option.id());
    assert_eq!(settlement_fill.order_side, OrderSide::Sell);
    assert_eq!(settlement_fill.last_qty, position.quantity);
    assert_eq!(settlement_fill.last_px, Price::from("11.00"));
    assert_eq!(settlement_fill.position_id, Some(position.id));
    assert!(engine.is_expiration_processed());
}

#[rstest]
fn test_deferred_option_expiry_cancels_orders_and_rejects_submissions(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(cache.clone());
    let expiration_ns = UnixNanos::from(2_000_000_000_u64);
    let option = InstrumentAny::OptionContract(option_contract(
        InstrumentId::from("SPX.OPRA"),
        "OPRA",
        expiration_ns,
        OptionKind::Call,
        SettlementType::Cash,
    ));
    let instrument_id = option.id();
    cache.borrow_mut().add_instrument(option.clone()).unwrap();

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(UnixNanos::from(1));

    let mut engine = get_order_matching_engine(
        option,
        Some(clock.clone()),
        Some(cache.clone()),
        Some(AccountType::Margin),
        Some(OrderMatchingEngineConfig {
            defer_option_settlement: true,
            ..Default::default()
        }),
    );

    engine.process_quote_tick(&QuoteTick::new(
        instrument_id,
        Price::from("4.90"),
        Price::from("5.00"),
        Quantity::from(10),
        Quantity::from(10),
        1.into(),
        1.into(),
    ));
    let resting_id = ClientOrderId::from("RESTING-001");
    let mut resting = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .price(Price::from("1.00"))
        .client_order_id(resting_id)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(resting.clone(), None, None, false)
        .unwrap();
    engine.process_order(&mut resting, account_id);
    clear_order_event_handler_messages(&handler);

    clock.borrow_mut().set_time(expiration_ns);
    engine.iterate(expiration_ns, AggressorSide::NoAggressor);
    assert!(!engine.is_expiration_processed());
    engine.process_quote_tick(&QuoteTick::new(
        instrument_id,
        Price::from("0.40"),
        Price::from("0.50"),
        Quantity::from(10),
        Quantity::from(10),
        expiration_ns,
        expiration_ns,
    ));
    let rejected_id = ClientOrderId::from("EXPIRED-001");
    let mut submitted = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .client_order_id(rejected_id)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(submitted.clone(), None, None, false)
        .unwrap();
    engine.process_order(&mut submitted, account_id);
    engine.process_instrument_expiration(expiration_ns);

    let events = get_order_event_handler_messages(&handler);

    let [
        OrderEventAny::Canceled(canceled),
        OrderEventAny::Rejected(rejected),
    ] = events.as_slice()
    else {
        panic!("Expected cancellation and rejection, received {events:?}");
    };

    assert_eq!(canceled.client_order_id, resting_id);
    assert_eq!(rejected.client_order_id, rejected_id);
    assert_eq!(
        rejected.reason,
        Ustr::from("Contract SPX211217C00150000.OPRA has expired and is pending resolution")
    );
    assert_eq!(
        cache.borrow().order(&resting_id).unwrap().status(),
        OrderStatus::Canceled
    );
    assert_eq!(
        cache.borrow().order(&rejected_id).unwrap().status(),
        OrderStatus::Rejected
    );
    assert!(engine.is_expiration_processed());
}

#[rstest]
fn test_reset_restores_market_status_after_option_expiry(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let _order_event_handler = order_event_handler_with_cache(cache.clone());

    let venue = "OPRA";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let option = InstrumentAny::OptionContract(option_contract(
        InstrumentId::from("SPX.OPRA"),
        venue,
        expiration_ns,
        OptionKind::Call,
        SettlementType::Cash,
    ));
    let underlying = InstrumentAny::IndexInstrument(underlying_index(venue));

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_instrument(underlying.clone())
        .unwrap();
    cache
        .borrow_mut()
        .add_index_price(IndexPriceUpdate::new(
            underlying.id(),
            Price::from("160.00"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();

    open_long_option_position(
        &cache,
        &option,
        account_id,
        Quantity::from(1),
        Price::from("5.00"),
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(expiration_ns);

    let mut engine = OrderMatchingEngine::new(
        option,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache,
        OrderMatchingEngineConfig::default(),
    );

    engine.iterate(expiration_ns, AggressorSide::NoAggressor);
    assert!(engine.is_expiration_processed());
    assert_eq!(engine.market_status, MarketStatus::Closed);

    // `SimulatedExchange::reset` reuses its matching engines across runs, so a
    // status left closed by expiry would reject orders from the next run.
    engine.reset();

    assert_eq!(engine.market_status, MarketStatus::Open);
}

#[rstest]
#[case(None)]
#[case(Some("7.50"))]
fn test_option_physical_settlement_delivers_underlying(
    account_id: AccountId,
    #[case] close_price: Option<&str>,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let venue = "OPRA";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let option = InstrumentAny::OptionContract(option_contract(
        InstrumentId::from("AAPL.OPRA"),
        venue,
        expiration_ns,
        OptionKind::Call,
        SettlementType::Physical,
    ));
    let underlying = InstrumentAny::Equity(underlying_equity(venue));

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_instrument(underlying.clone())
        .unwrap();

    // ITM call: spot 160 > strike 149 -> exercise into long underlying at strike
    cache
        .borrow_mut()
        .add_trade(TradeTick::new(
            underlying.id(),
            Price::from("160.00"),
            Quantity::from(1),
            AggressorSide::NoAggressor,
            TradeId::from("U-1"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();

    let position = open_long_option_position(
        &cache,
        &option,
        account_id,
        Quantity::from(1),
        Price::from("5.00"),
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(expiration_ns);

    let mut engine = OrderMatchingEngine::new(
        option.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    if let Some(close_price) = close_price {
        engine.process_instrument_close(InstrumentClose::new(
            option.id(),
            Price::from(close_price),
            InstrumentCloseType::ContractExpired,
            expiration_ns,
            expiration_ns,
        ));
    } else {
        engine.iterate(expiration_ns, AggressorSide::NoAggressor);
    }

    let events = get_order_event_handler_messages(&order_event_handler);
    let close_client_order_id =
        settlement_client_order_id(&cache, &format!("EXPIRATION_{venue}_PHYSICAL_CLOSE"));
    let open_client_order_id =
        settlement_client_order_id(&cache, &format!("EXPIRATION_{venue}_PHYSICAL_OPEN"));
    let close_ids =
        assert_full_width_independent_settlement_ids(&events, close_client_order_id, venue);
    let open_ids =
        assert_full_width_independent_settlement_ids(&events, open_client_order_id, venue);
    assert_eq!(
        close_ids
            .into_iter()
            .chain(open_ids)
            .collect::<HashSet<_>>()
            .len(),
        6,
        "Physical settlement leg IDs must all be independent",
    );
    let fills: Vec<OrderFilled> = events
        .into_iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();

    let close_fill = fills
        .iter()
        .find(|f| f.client_order_id == close_client_order_id)
        .expect("Expected option close fill");
    let underlying_fill = fills
        .iter()
        .find(|f| f.client_order_id == open_client_order_id)
        .expect("Expected underlying open fill");

    assert_eq!(close_fill.instrument_id, option.id());
    assert_eq!(close_fill.order_side, OrderSide::Sell);
    assert_eq!(close_fill.last_qty, position.quantity);

    // Delivery at strike carries the intrinsic value, so a close price must not add it again
    assert_eq!(close_fill.last_px, Price::from("0.00"));
    assert_eq!(close_fill.position_id, Some(position.id));

    // Underlying leg buys at strike (long call exercise: receive underlying).
    assert_eq!(underlying_fill.instrument_id, underlying.id());
    assert_eq!(underlying_fill.order_side, OrderSide::Buy);
    assert_eq!(underlying_fill.last_px, Price::from("149.00"));
    assert_eq!(underlying_fill.position_id, None);
}

#[rstest]
fn test_option_physical_settlement_protects_netting_slot_while_delivery_is_queued() {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let expiration = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let underlying = InstrumentAny::Equity(underlying_equity("IB"));
    let underlying_id = underlying.id();
    cache.borrow_mut().add_instrument(underlying).unwrap();
    cache
        .borrow_mut()
        .add_trade(TradeTick::new(
            underlying_id,
            Price::from("160.00"),
            Quantity::from(1),
            AggressorSide::NoAggressor,
            TradeId::from("SPOT"),
            1.into(),
            1.into(),
        ))
        .unwrap();

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(expiration);
    let pending = Rc::new(RefCell::new(Vec::new()));

    for venue in ["OPRA", "ARCA"] {
        let account_id = AccountId::from(format!("{venue}-001"));
        let client_id = ClientId::from(venue);
        let option = InstrumentAny::OptionContract(option_contract(
            underlying_id,
            venue,
            expiration,
            OptionKind::Call,
            SettlementType::Physical,
        ));

        {
            let mut cache = cache.borrow_mut();
            cache.add_instrument(option.clone()).unwrap();
            cache.add_client_account(client_id, account_id);
            cache.add_client_execution_settings(client_id, option.id().venue, OmsType::Netting);
            cache.add_client_route(client_id, option.id().venue);
        }

        open_long_option_position_with_ids(
            &cache,
            &option,
            account_id,
            Quantity::from(1),
            Price::from("5.00"),
            ClientOrderId::from(venue),
            VenueOrderId::from(venue),
            PositionId::from(venue),
            TradeId::from(venue),
        );

        let mut engine = OrderMatchingEngine::new(
            option,
            1,
            FillModelHandle::default(),
            FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
            BookType::L1_MBP,
            OmsType::Netting,
            AccountType::Margin,
            clock.clone(),
            cache.clone(),
            OrderMatchingEngineConfig::default(),
        );

        let events = pending.clone();
        engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
        engine.process_instrument_expiration(expiration);
    }

    let events = pending.borrow();

    let fills: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();

    let [close, delivery] = fills.as_slice() else {
        panic!("Expected only the first settlement plan, received {events:?}");
    };

    assert_eq!(close.account_id, AccountId::from("OPRA-001"));
    assert_eq!(delivery.account_id, AccountId::from("OPRA-001"));
    assert_eq!(delivery.instrument_id, underlying_id);
    assert_eq!(delivery.last_qty, Quantity::from(1));
    assert_eq!(delivery.last_px, Price::from("149.00"));
    assert!(
        cache
            .borrow()
            .positions_open(None, Some(&underlying_id), None, None, None)
            .is_empty()
    );
}

#[rstest]
fn test_option_physical_settlement_persistence_failure_still_dispatches(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));

    let venue = "OPRA";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let option = InstrumentAny::OptionContract(option_contract(
        InstrumentId::from("AAPL.OPRA"),
        venue,
        expiration_ns,
        OptionKind::Call,
        SettlementType::Physical,
    ));
    let underlying = InstrumentAny::Equity(underlying_equity(venue));

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_instrument(underlying.clone())
        .unwrap();
    cache
        .borrow_mut()
        .add_trade(TradeTick::new(
            underlying.id(),
            Price::from("160.00"),
            Quantity::from(1),
            AggressorSide::NoAggressor,
            TradeId::from("U-FAIL"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();
    let option_position = open_long_option_position(
        &cache,
        &option,
        account_id,
        Quantity::from(1),
        Price::from("5.00"),
    );

    let option_id = option.id();
    let (database, database_control) = FailNthAddOrderDatabase::create();
    cache.borrow_mut().set_database(Box::new(database));

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    // Start one tick before expiry: `process_order` rejects orders on an
    // already-expired instrument, so the resting order must be accepted first.
    clock
        .borrow_mut()
        .set_time(UnixNanos::from(expiration_ns.as_u64() - 1));

    let engine = OrderMatchingEngine::new(
        option,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock.clone(),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let mut engine = CachingEngine {
        engine,
        cache: cache.clone(),
    };

    let events = Rc::new(RefCell::new(Vec::new()));
    let event_handler = Rc::clone(&events);
    engine.set_event_handler(Rc::new(move |event| {
        event_handler.borrow_mut().push(event);
    }));

    let resting_client_order_id = ClientOrderId::from("O-RESTING-OPTION-1");
    let mut resting_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(option_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00"))
        .quantity(Quantity::from(1))
        .client_order_id(resting_client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut resting_order, account_id);
    let order_ids_before_failure = cache
        .borrow()
        .client_order_ids_view(None, None, None, None)
        .into_owned();
    let position_order_ids_before_failure: HashSet<ClientOrderId> = cache
        .borrow()
        .orders_for_position(&option_position.id)
        .into_iter()
        .map(|order| order.client_order_id())
        .collect();
    // Arm the fault only now: the resting order's own DB write must not
    // consume the counter (it resets on set), so call 2 is the second
    // settlement leg.
    database_control.set_fail_add_order_on(Some(2));
    events.borrow_mut().clear();

    clock.borrow_mut().set_time(expiration_ns);
    engine.iterate(expiration_ns, AggressorSide::NoAggressor);

    database_control.set_fail_add_order_on(None);
    let order_ids_after_failure = cache
        .borrow()
        .client_order_ids_view(None, None, None, None)
        .into_owned();
    let position_order_ids_after_failure: HashSet<ClientOrderId> = cache
        .borrow()
        .orders_for_position(&option_position.id)
        .into_iter()
        .map(|order| order.client_order_id())
        .collect();

    let option_b = InstrumentAny::OptionContract(option_contract(
        InstrumentId::from("AAPL.OPRA"),
        venue,
        expiration_ns,
        OptionKind::Put,
        SettlementType::Physical,
    ));
    cache.borrow_mut().add_instrument(option_b.clone()).unwrap();
    open_long_option_position_with_ids(
        &cache,
        &option_b,
        account_id,
        Quantity::from(1),
        Price::from("5.00"),
        ClientOrderId::from("OPT-OPEN-2"),
        VenueOrderId::from("OPT-OPEN-2"),
        PositionId::from("P-OPT-2"),
        TradeId::from("OPT-OPEN-2"),
    );

    let option_b_clock = Rc::new(RefCell::new(VirtualClock::new()));
    option_b_clock.borrow_mut().set_time(expiration_ns);

    let option_b_engine = OrderMatchingEngine::new(
        option_b,
        2,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        option_b_clock,
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let mut option_b_engine = CachingEngine {
        engine: option_b_engine,
        cache: cache.clone(),
    };

    option_b_engine.iterate(expiration_ns, AggressorSide::NoAggressor);

    assert!(
        option_b_engine.is_expiration_processed(),
        "Second option must settle after the first option persistence failure",
    );
    assert!(
        order_ids_before_failure.is_subset(&order_ids_after_failure),
        "Settlement plan must not remove any existing order ID",
    );
    let added_order_ids: HashSet<ClientOrderId> = order_ids_after_failure
        .difference(&order_ids_before_failure)
        .copied()
        .collect();
    assert_eq!(
        added_order_ids.len(),
        2,
        "Settlement plan must expose both indexed settlement order IDs",
    );
    let cache_ref = cache.borrow();
    let registered_order_count = added_order_ids
        .iter()
        .filter(|client_order_id| cache_ref.order(client_order_id).is_some())
        .count();
    assert_eq!(
        registered_order_count, 2,
        "Both settlement legs must resolve to order objects after persistence failure",
    );
    assert_eq!(
        added_order_ids
            .iter()
            .filter(|client_order_id| cache_ref.order(client_order_id).is_none())
            .count(),
        0,
        "Persistence failure must not leave a stale order ID index",
    );
    drop(cache_ref);
    assert!(
        position_order_ids_before_failure.is_subset(&position_order_ids_after_failure),
        "Settlement plan must not remove any position-order relationship",
    );
    let added_position_order_ids: HashSet<ClientOrderId> = position_order_ids_after_failure
        .difference(&position_order_ids_before_failure)
        .copied()
        .collect();
    let cache_ref = cache.borrow();
    // Identify the legs by instrument rather than by set size: only the option close leg
    // carries a position ID, the underlying open leg is planned with `position_id: None`.
    let close_order_id = added_order_ids
        .iter()
        .copied()
        .find(|client_order_id| {
            cache_ref
                .order(client_order_id)
                .is_some_and(|order| order.instrument_id() == option_id)
        })
        .expect("option close settlement order");
    let open_order_id = added_order_ids
        .iter()
        .copied()
        .find(|client_order_id| *client_order_id != close_order_id)
        .expect("underlying open settlement order");
    assert_eq!(
        added_position_order_ids,
        HashSet::from([close_order_id]),
        "Only the option close leg must retain the option position relationship",
    );
    assert_eq!(
        cache_ref.position_id(&close_order_id),
        Some(&option_position.id),
        "The option close leg must resolve to its option position",
    );
    assert_eq!(
        cache_ref.position_id(&open_order_id),
        None,
        "The underlying open leg is planned without a position ID",
    );
    drop(cache_ref);

    let dispatched = events.borrow();

    let accepted: Vec<_> = dispatched
        .iter()
        .filter_map(|event| {
            if let OrderEventAny::Accepted(event) = event {
                Some(event.client_order_id)
            } else {
                None
            }
        })
        .collect();

    let filled: Vec<_> = dispatched
        .iter()
        .filter_map(|event| {
            if let OrderEventAny::Filled(event) = event {
                Some(event.client_order_id)
            } else {
                None
            }
        })
        .collect();

    assert_eq!(accepted, vec![close_order_id, open_order_id]);
    assert_eq!(filled, vec![close_order_id, open_order_id]);
    drop(dispatched);
    assert!(
        events.borrow().iter().any(|event| matches!(
            event,
            OrderEventAny::Canceled(canceled) if canceled.client_order_id == resting_client_order_id
        )),
        "Open orders must be canceled at expiry despite persistence failure",
    );
    assert!(
        engine.is_expiration_processed(),
        "Persistence failure must not prevent option expiration",
    );

    events.borrow_mut().clear();
    engine.process_instrument_expiration(UnixNanos::from(expiration_ns.as_u64() + 1));
    assert!(
        events.borrow().is_empty(),
        "Processed expiration must not dispatch duplicate events",
    );
}

#[rstest]
fn test_marketable_resting_limit_at_expiration_boundary_fills_before_close(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let activation = UnixNanos::from(
        u64::try_from(utc_timestamp(2021, 9, 10, 0, 0, 0).as_nanosecond()).unwrap(),
    );
    let expiration_ns = UnixNanos::from(
        u64::try_from(utc_timestamp(2099, 12, 17, 0, 0, 0).as_nanosecond()).unwrap(),
    );
    let instrument =
        InstrumentAny::FuturesContract(futures_contract_es(Some(activation), Some(expiration_ns)));

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock
        .borrow_mut()
        .set_time(UnixNanos::from(activation.as_u64() + 1));

    let engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig {
            use_position_ids: true,
            ..Default::default()
        },
    );

    let mut engine = CachingEngine {
        engine,
        cache: cache.clone(),
    };

    // Seed an ask so the opening market BUY fills.
    let opening_ask = OrderBookDeltaTestBuilder::new(instrument.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("4501.00"),
            Quantity::from(10),
            1,
        ))
        .build();
    engine.process_order_book_delta(&opening_ask).unwrap();

    let mut buy_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .client_order_id(ClientOrderId::from("OPEN-1"))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(buy_order.clone(), None, None, false)
        .unwrap();
    engine.process_order(&mut buy_order, account_id);

    // Materialize the position from the opening fill.
    let mut opening_fill = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .expect("Expected an opening fill");
    opening_fill.position_id = Some(PositionId::from("P-001"));
    let position = Position::new(&instrument, opening_fill);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    clear_order_event_handler_messages(&order_event_handler);

    // Submit a passive SELL limit at 4502 (above current best ask, so it rests).
    let close_client_order_id = ClientOrderId::from("CLOSE-LIMIT-1");
    let mut close_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .price(Price::from("4502.00"))
        .quantity(Quantity::from(1))
        .client_order_id(close_client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut close_order, account_id);

    // Drive iterate exactly at expiration_ns with a buy delta crossing 4502.
    // Matching must fill the resting limit before check_instrument_expiration.
    let crossing_bid = OrderBookDeltaTestBuilder::new(instrument.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("4503.00"),
            Quantity::from(1),
            2,
        ))
        .ts_init(expiration_ns)
        .build();
    engine.process_order_book_delta(&crossing_bid).unwrap();

    let messages = get_order_event_handler_messages(&order_event_handler);
    let limit_fill_idx = messages
        .iter()
        .position(|e| {
            matches!(
                e,
                OrderEventAny::Filled(f) if f.client_order_id == close_client_order_id
            )
        })
        .expect("Expected resting limit to fill at boundary tick");

    let limit_fill = match &messages[limit_fill_idx] {
        OrderEventAny::Filled(f) => f,
        _ => unreachable!(),
    };
    assert_eq!(limit_fill.last_qty, Quantity::from(1));

    // Matching must run before instrument-expiration handling so the resting
    // limit fills before any EXPIRATION-* close order is generated.
    let expiration_event_idx = messages.iter().position(|e| {
        matches!(
            e,
            OrderEventAny::Filled(f) if f.client_order_id.as_str().starts_with("EXPIRATION-")
        )
    });

    if let Some(exp_idx) = expiration_event_idx {
        assert!(
            limit_fill_idx < exp_idx,
            "Resting limit must fill before EXPIRATION close fires"
        );
    }
}

fn run_otm_expiry_case(
    kind: OptionKind,
    spot: Price,
    close_price: Option<Price>,
    expected_close_price: Price,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let venue = "OPRA";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let option = InstrumentAny::OptionContract(option_contract(
        InstrumentId::from("AAPL.OPRA"),
        venue,
        expiration_ns,
        kind,
        SettlementType::Physical,
    ));
    let underlying = InstrumentAny::Equity(underlying_equity(venue));

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_instrument(underlying.clone())
        .unwrap();

    cache
        .borrow_mut()
        .add_trade(TradeTick::new(
            underlying.id(),
            spot,
            Quantity::from(1),
            AggressorSide::NoAggressor,
            TradeId::from("U-1"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();

    let position = open_long_option_position(
        &cache,
        &option,
        account_id,
        Quantity::from(1),
        Price::from("5.00"),
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(expiration_ns);

    let mut engine = OrderMatchingEngine::new(
        option.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    if let Some(close_price) = close_price {
        engine.process_instrument_close(InstrumentClose::new(
            option.id(),
            close_price,
            InstrumentCloseType::ContractExpired,
            expiration_ns,
            expiration_ns,
        ));
    } else {
        engine.iterate(expiration_ns, AggressorSide::NoAggressor);
    }

    let events = get_order_event_handler_messages(&order_event_handler);
    let client_order_id = settlement_client_order_id(&cache, &format!("EXPIRATION_{venue}_OTM"));
    assert_full_width_independent_settlement_ids(&events, client_order_id, venue);
    let fills: Vec<OrderFilled> = events
        .into_iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();

    let otm_fill = fills
        .iter()
        .find(|f| f.client_order_id == client_order_id)
        .expect("Expected OTM expiry fill");

    assert_eq!(otm_fill.instrument_id, option.id());
    assert_eq!(otm_fill.order_side, OrderSide::Sell);
    assert_eq!(otm_fill.last_qty, position.quantity);
    assert_eq!(otm_fill.last_px, expected_close_price);
    assert_eq!(otm_fill.position_id, Some(position.id));

    assert_eq!(
        fills.len(),
        1,
        "OTM path must emit exactly one settlement fill"
    );
}

#[rstest]
#[case::call_metadata(OptionKind::Call, Price::from("140.00"), None, Price::from("0.00"))]
#[case::put_metadata(OptionKind::Put, Price::from("160.00"), None, Price::from("0.00"))]
#[case::call_at_strike(OptionKind::Call, Price::from("149.00"), None, Price::from("0.00"))]
#[case::put_at_strike(OptionKind::Put, Price::from("149.00"), None, Price::from("0.00"))]
#[case::call_instrument_close(
    OptionKind::Call,
    Price::from("140.00"),
    Some(Price::from("7.50")),
    Price::from("7.50")
)]
fn test_option_otm_expiry_does_not_exercise(
    #[case] kind: OptionKind,
    #[case] spot: Price,
    #[case] close_price: Option<Price>,
    #[case] expected_close_price: Price,
    account_id: AccountId,
) {
    run_otm_expiry_case(kind, spot, close_price, expected_close_price, account_id);
}

#[rstest]
fn test_option_cash_settlement_put_pays_strike_minus_spot(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let venue = "OPRA";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let option = InstrumentAny::OptionContract(option_contract(
        InstrumentId::from("SPX.OPRA"),
        venue,
        expiration_ns,
        OptionKind::Put,
        SettlementType::Cash,
    ));
    let underlying = InstrumentAny::IndexInstrument(underlying_index(venue));

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_instrument(underlying.clone())
        .unwrap();

    // ITM put: spot 140 < strike 149 -> cash payout 9.00
    cache
        .borrow_mut()
        .add_index_price(IndexPriceUpdate::new(
            underlying.id(),
            Price::from("140.00"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();

    let position = open_long_option_position(
        &cache,
        &option,
        account_id,
        Quantity::from(1),
        Price::from("5.00"),
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(expiration_ns);

    let mut engine = OrderMatchingEngine::new(
        option.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    engine.iterate(expiration_ns, AggressorSide::NoAggressor);

    let client_order_id = settlement_client_order_id(&cache, &format!("EXPIRATION_{venue}_CASH"));
    let settlement_fill = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) if f.client_order_id == client_order_id => Some(f),
            _ => None,
        })
        .expect("Expected cash settlement fill");

    assert_eq!(settlement_fill.instrument_id, option.id());
    assert_eq!(settlement_fill.order_side, OrderSide::Sell);
    assert_eq!(settlement_fill.last_qty, position.quantity);
    assert_eq!(settlement_fill.last_px, Price::from("9.00"));
    assert_eq!(settlement_fill.position_id, Some(position.id));
}

#[rstest]
fn test_option_physical_settlement_put_flips_underlying_side(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let venue = "OPRA";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let option = InstrumentAny::OptionContract(option_contract(
        InstrumentId::from("AAPL.OPRA"),
        venue,
        expiration_ns,
        OptionKind::Put,
        SettlementType::Physical,
    ));
    let underlying = InstrumentAny::Equity(underlying_equity(venue));

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_instrument(underlying.clone())
        .unwrap();

    // ITM put: spot 140 < strike 149 -> long Put exercise sells underlying at strike
    cache
        .borrow_mut()
        .add_trade(TradeTick::new(
            underlying.id(),
            Price::from("140.00"),
            Quantity::from(1),
            AggressorSide::NoAggressor,
            TradeId::from("U-1"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();

    let position = open_long_option_position(
        &cache,
        &option,
        account_id,
        Quantity::from(1),
        Price::from("5.00"),
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(expiration_ns);

    let mut engine = OrderMatchingEngine::new(
        option,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    engine.iterate(expiration_ns, AggressorSide::NoAggressor);

    let open_client_order_id =
        settlement_client_order_id(&cache, &format!("EXPIRATION_{venue}_PHYSICAL_OPEN"));
    let fills: Vec<OrderFilled> = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .filter_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();

    let underlying_fill = fills
        .iter()
        .find(|f| f.client_order_id == open_client_order_id)
        .expect("Expected underlying open fill");

    // Long Put exercise -> sell underlying at strike (flipped from Long position side).
    assert_eq!(underlying_fill.instrument_id, underlying.id());
    assert_eq!(underlying_fill.order_side, OrderSide::Sell);
    assert_eq!(underlying_fill.last_px, Price::from("149.00"));
    assert_eq!(underlying_fill.last_qty, position.quantity);
    assert_eq!(underlying_fill.position_id, None);
}

#[rstest]
fn test_check_instrument_expiration_fallback_uses_book(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let activation = UnixNanos::from(
        u64::try_from(utc_timestamp(2021, 9, 10, 0, 0, 0).as_nanosecond()).unwrap(),
    );
    let expiration_ns = UnixNanos::from(
        u64::try_from(utc_timestamp(2099, 12, 17, 0, 0, 0).as_nanosecond()).unwrap(),
    );
    let instrument =
        InstrumentAny::FuturesContract(futures_contract_es(Some(activation), Some(expiration_ns)));

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock
        .borrow_mut()
        .set_time(UnixNanos::from(activation.as_u64() + 1));

    let fee_model =
        FeeModelAny::Fixed(FixedFeeModel::new(Money::new(0.0, Currency::USD()), None).unwrap());
    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        fee_model.into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig {
            use_position_ids: true,
            ..Default::default()
        },
    );

    let opening_ask = OrderBookDeltaTestBuilder::new(instrument.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("4501.00"),
            Quantity::from(10),
            1,
        ))
        .build();
    engine.process_order_book_delta(&opening_ask).unwrap();

    let opening_bid = OrderBookDeltaTestBuilder::new(instrument.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("4499.00"),
            Quantity::from(10),
            2,
        ))
        .build();
    engine.process_order_book_delta(&opening_bid).unwrap();

    let mut buy_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .client_order_id(ClientOrderId::from("OPEN-1"))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(buy_order.clone(), None, None, false)
        .unwrap();
    engine.process_order(&mut buy_order, account_id);

    let mut opening_fill = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .expect("Expected an opening fill");
    opening_fill.position_id = Some(PositionId::from("P-001"));
    let position = Position::new(&instrument, opening_fill);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    clear_order_event_handler_messages(&order_event_handler);

    // Expire via timestamp with no InstrumentClose
    // The fallback goes through fill_market_order -> book bid 4499.
    let trigger_delta = OrderBookDeltaTestBuilder::new(instrument.id())
        .book_action(BookAction::Update)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("4499.00"),
            Quantity::from(10),
            2,
        ))
        .ts_init(expiration_ns)
        .build();
    engine.process_order_book_delta(&trigger_delta).unwrap();

    let messages = get_order_event_handler_messages(&order_event_handler);
    let accepted_idx = messages
        .iter()
        .position(|e| {
            matches!(
                e,
                OrderEventAny::Accepted(a) if a.client_order_id.as_str().starts_with("EXPIRATION-")
            )
        })
        .expect("Expected OrderAccepted for the EXPIRATION close order");
    let fill_idx = messages
        .iter()
        .position(|e| {
            matches!(
                e,
                OrderEventAny::Filled(f) if f.client_order_id.as_str().starts_with("EXPIRATION-")
            )
        })
        .expect("Expected OrderFilled for the EXPIRATION close order");
    assert!(
        accepted_idx < fill_idx,
        "OrderAccepted must precede OrderFilled for fallback fill_market_order path"
    );

    let fill = match &messages[fill_idx] {
        OrderEventAny::Filled(f) => f,
        _ => unreachable!(),
    };
    assert_eq!(fill.order_side, OrderSide::Sell);
    assert_eq!(fill.last_qty, Quantity::from(1));
    assert_eq!(fill.last_px, Price::from("4499.00"));
    // Netting OMS nulls position_id in apply_fills; only the fill price proves
    // the book was consulted.
    let _ = position;
}

#[rstest]
fn test_process_option_expiry_no_positions_is_noop(account_id: AccountId) {
    let _ = account_id;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let venue = "OPRA";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let option = InstrumentAny::OptionContract(option_contract(
        InstrumentId::from("AAPL.OPRA"),
        venue,
        expiration_ns,
        OptionKind::Call,
        SettlementType::Physical,
    ));

    cache.borrow_mut().add_instrument(option.clone()).unwrap();

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(expiration_ns);

    let mut engine = OrderMatchingEngine::new(
        option,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache,
        OrderMatchingEngineConfig::default(),
    );

    engine.iterate(expiration_ns, AggressorSide::NoAggressor);

    let messages = get_order_event_handler_messages(&order_event_handler);
    assert!(
        messages
            .iter()
            .all(|e| !matches!(e, OrderEventAny::Filled(_))),
        "No fills should be emitted when no positions exist"
    );
}

#[rstest]
#[case::missing_id(None, Some(SettlementType::Cash))]
#[case::missing_terms(Some("AAPL.NASDAQ"), None)]
#[case::instrument_not_cached(Some("AAPL.NYSE"), Some(SettlementType::Cash))]
fn test_option_expiry_waits_for_declared_terms_and_instrument(
    account_id: AccountId,
    #[case] underlying_id: Option<&str>,
    #[case] settlement_type: Option<SettlementType>,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(cache.clone());
    let expiry = UnixNanos::from(2_000_000_000_u64);
    let underlying = underlying_equity("NASDAQ");
    let mut option = option_contract(
        underlying.id,
        "NASDAQ",
        expiry,
        OptionKind::Call,
        SettlementType::Cash,
    );
    let complete_option = InstrumentAny::OptionContract(option.clone());
    option.underlying_instrument_id = underlying_id.map(InstrumentId::from);
    option.settlement_type = settlement_type;
    let option = InstrumentAny::OptionContract(option);

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::Equity(underlying.clone()))
        .unwrap();
    cache
        .borrow_mut()
        .add_trade(TradeTick::new(
            underlying.id,
            Price::from("160.00"),
            Quantity::from(1),
            AggressorSide::NoAggressor,
            TradeId::from("UNDERLYING"),
            1.into(),
            1.into(),
        ))
        .unwrap();
    let position = open_long_option_position(
        &cache,
        &option,
        account_id,
        Quantity::from(2),
        Price::from("5.00"),
    );
    let mut engine = get_order_matching_engine(
        option,
        None,
        Some(cache.clone()),
        Some(AccountType::Margin),
        None,
    );

    engine.process_instrument_expiration(expiry);

    let events = get_order_event_handler_messages(&handler);
    assert!(!engine.is_expiration_processed());
    assert_eq!(
        events
            .iter()
            .map(OrderEventAny::event_type)
            .collect::<Vec<_>>(),
        [OrderEventType::Canceled],
    );

    {
        let cache = cache.borrow();
        assert_eq!(
            cache.position(&position.id).unwrap().quantity,
            Quantity::from(2)
        );
        assert_eq!(
            cache
                .client_order_ids_view(None, None, None, None)
                .into_owned(),
            [ClientOrderId::from("OPT-OPEN-1")].into_iter().collect(),
        );
    }

    clear_order_event_handler_messages(&handler);
    engine.update_instrument(complete_option).unwrap();
    engine.process_instrument_expiration(expiry);

    let events = get_order_event_handler_messages(&handler);

    let [OrderEventAny::Accepted(_), OrderEventAny::Filled(fill)] = events.as_slice() else {
        panic!("Expected one settlement after supplying the required data, received {events:?}");
    };

    assert!(engine.is_expiration_processed());
    assert_eq!(fill.position_id, Some(position.id));
    assert_eq!(fill.last_qty, Quantity::from(2));
    assert_eq!(fill.last_px, Price::from("11.00"));
}

#[rstest]
fn test_option_cash_settlement_uses_declared_equity(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(cache.clone());
    let expiry = UnixNanos::from(2_000_000_000_u64);
    let mut underlying = underlying_equity("NASDAQ");
    underlying.price_precision = 3;
    underlying.price_increment = Price::from("0.001");
    let mut option = option_contract(
        underlying.id,
        "OPRA",
        expiry,
        OptionKind::Call,
        SettlementType::Cash,
    );
    option.multiplier = Quantity::from(100);
    let option = InstrumentAny::OptionContract(option);
    cache.borrow_mut().add_instrument(option.clone()).unwrap();

    for (equity, price) in [
        (underlying_equity("OPRA"), Price::from("190.00")),
        (underlying, Price::from("160.125")),
    ] {
        let id = equity.id;
        cache.borrow_mut().add_instrument(equity.into()).unwrap();
        cache
            .borrow_mut()
            .add_trade(TradeTick::new(
                id,
                price,
                Quantity::from(1),
                AggressorSide::NoAggressor,
                TradeId::from("UNDERLYING"),
                1.into(),
                1.into(),
            ))
            .unwrap();
    }

    let position = open_long_option_position(
        &cache,
        &option,
        account_id,
        Quantity::from(2),
        Price::from("5.00"),
    );
    let mut engine = get_order_matching_engine(
        option.clone(),
        None,
        Some(cache),
        Some(AccountType::Margin),
        None,
    );

    engine.process_instrument_expiration(expiry);

    let events = get_order_event_handler_messages(&handler);

    let fills: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();

    let [fill] = fills.as_slice() else {
        panic!("Expected one cash settlement fill, received {fills:?}");
    };

    assert!(engine.is_expiration_processed());
    assert_eq!(fill.trader_id, position.trader_id);
    assert_eq!(fill.strategy_id, position.strategy_id);
    assert_eq!(fill.instrument_id, option.id());
    assert_eq!(fill.account_id, account_id);
    assert_eq!(fill.position_id, Some(position.id));
    assert_eq!(fill.order_side, OrderSide::Sell);
    assert_eq!(fill.last_qty, Quantity::from(2));
    assert_eq!(fill.last_px, Price::from("11.125"));
    assert_eq!(fill.currency, Currency::USD());
    assert_eq!(fill.commission, Some(Money::zero(Currency::USD())));
    assert_eq!(fill.ts_event, expiry);
    assert_eq!(fill.ts_init, expiry);

    let mut closed = position;
    closed.apply(fill);
    assert_eq!(closed.side, PositionSide::Flat);
    assert_eq!(closed.quantity, Quantity::zero(0));
    assert_eq!(closed.settlement_currency, Currency::USD());
    assert_eq!(closed.realized_pnl, Some(Money::from("1225 USD")));
}

#[rstest]
fn test_process_option_expiry_missing_underlying_price_retries_with_close_preserved(
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let venue = "OPRA";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let option = InstrumentAny::OptionContract(option_contract(
        InstrumentId::from("AAPL.OPRA"),
        venue,
        expiration_ns,
        OptionKind::Call,
        SettlementType::Physical,
    ));
    let option_id = option.id();
    let underlying = InstrumentAny::Equity(underlying_equity(venue));

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_instrument(underlying.clone())
        .unwrap();
    // NB: no TradeTick added, so cache.price(LAST) is None.

    let _position = open_long_option_position(
        &cache,
        &option,
        account_id,
        Quantity::from(1),
        Price::from("5.00"),
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    // Start one tick before expiry: `process_order` rejects orders on an
    // already-expired instrument, so the resting order must be accepted first.
    // The instrument close below triggers expiration regardless of clock time.
    clock
        .borrow_mut()
        .set_time(UnixNanos::from(expiration_ns.as_u64() - 1));

    let engine = OrderMatchingEngine::new(
        option,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let mut engine = CachingEngine {
        engine,
        cache: cache.clone(),
    };

    let resting_client_order_id = ClientOrderId::from("O-RESTING-OPTION-2");
    let mut resting_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(option_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00"))
        .quantity(Quantity::from(1))
        .client_order_id(resting_client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut resting_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    let close = InstrumentClose::new(
        option_id,
        Price::from("7.50"),
        InstrumentCloseType::ContractExpired,
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_instrument_close(close);

    assert!(
        !engine.is_expiration_processed(),
        "Missing price must not commit option expiration",
    );
    assert!(
        get_order_event_handler_messages(&order_event_handler).iter().any(|event| matches!(
            event,
            OrderEventAny::Canceled(canceled) if canceled.client_order_id == resting_client_order_id
        )),
        "Open orders must be canceled at the first trigger even while settlement defers",
    );
    assert!(
        get_order_event_handler_messages(&order_event_handler)
            .iter()
            .all(|event| !matches!(event, OrderEventAny::Filled(_))),
        "Missing price must not dispatch a settlement fill",
    );

    clear_order_event_handler_messages(&order_event_handler);
    let probe_client_order_id = ClientOrderId::from("O-PROBE-OPTION-2");
    let mut probe_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(option_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00"))
        .quantity(Quantity::from(1))
        .client_order_id(probe_client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut probe_order, account_id);

    let events = get_order_event_handler_messages(&order_event_handler);
    let rejected = events.iter().find_map(|event| match event {
        OrderEventAny::Rejected(rejected) if rejected.client_order_id == probe_client_order_id => {
            Some(rejected)
        }
        _ => None,
    });
    assert!(
        rejected.is_some(),
        "Expected pending-resolution rejection, received {events:?}",
    );
    assert!(
        rejected.unwrap().reason.contains("pending resolution"),
        "Expected pending-resolution rejection reason",
    );
    assert!(
        events.iter().all(|event| !matches!(
            event,
            OrderEventAny::Accepted(accepted)
                if accepted.client_order_id == probe_client_order_id
        )),
        "Deferred option expiry must not accept the probe order",
    );
    assert!(
        !engine.order_exists(probe_client_order_id),
        "Deferred option expiry must keep the probe order out of the matching core",
    );

    clear_order_event_handler_messages(&order_event_handler);
    cache
        .borrow_mut()
        .add_trade(TradeTick::new(
            underlying.id(),
            Price::from("160.00"),
            Quantity::from(1),
            AggressorSide::NoAggressor,
            TradeId::from("U-LATE"),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();

    engine.process_instrument_expiration(UnixNanos::from(2));

    assert!(
        engine.is_expiration_processed(),
        "Option expiration must commit after the retry succeeds",
    );
    let events = get_order_event_handler_messages(&order_event_handler);
    let client_order_id =
        settlement_client_order_id(&cache, &format!("EXPIRATION_{venue}_PHYSICAL_CLOSE"));
    assert!(
        events.iter().any(
            |event| matches!(event, OrderEventAny::Filled(fill) if fill.client_order_id == client_order_id)
        ),
        "Preserved instrument close must trigger settlement before timestamp expiration",
    );
}

#[rstest]
fn test_option_expiration_cancellation_latched_across_deferred_retries(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));

    let venue = "OPRA";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let option = InstrumentAny::OptionContract(option_contract(
        InstrumentId::from("AAPL.OPRA"),
        venue,
        expiration_ns,
        OptionKind::Call,
        SettlementType::Physical,
    ));
    let option_id = option.id();
    let underlying = InstrumentAny::Equity(underlying_equity(venue));

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache.borrow_mut().add_instrument(underlying).unwrap();
    // NB: no TradeTick added, so settlement defers on the missing price.

    let _position = open_long_option_position(
        &cache,
        &option,
        account_id,
        Quantity::from(1),
        Price::from("5.00"),
    );

    // An Accepted (open) order in the cache whose status never advances: the
    // collection-only handler below does not apply events back to the cache,
    // modeling a queuing consumer that has not yet processed the
    // cancellation when the next expiration retry scans the cache.
    let resting_client_order_id = ClientOrderId::from("O-RESTING-OPTION-3");
    let mut resting_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(option_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00"))
        .quantity(Quantity::from(1))
        .client_order_id(resting_client_order_id)
        .submit(true)
        .build();
    resting_order
        .apply(TestOrderEventStubs::accepted(
            &resting_order,
            account_id,
            VenueOrderId::from("V-RESTING-3"),
        ))
        .unwrap();
    cache
        .borrow_mut()
        .add_order(resting_order, None, None, false)
        .unwrap();

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(expiration_ns);
    let mut engine = OrderMatchingEngine::new(
        option,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache,
        OrderMatchingEngineConfig::default(),
    );
    let events = Rc::new(RefCell::new(Vec::new()));
    let event_handler = Rc::clone(&events);
    engine.set_event_handler(Rc::new(move |event| {
        event_handler.borrow_mut().push(event);
    }));

    engine.process_instrument_expiration(expiration_ns);
    engine.process_instrument_expiration(UnixNanos::from(expiration_ns.as_u64() + 1));

    assert!(
        !engine.is_expiration_processed(),
        "Missing price must keep deferring across both checks",
    );
    let canceled_count = events
        .borrow()
        .iter()
        .filter(|event| matches!(
            event,
            OrderEventAny::Canceled(canceled) if canceled.client_order_id == resting_client_order_id
        ))
        .count();
    assert_eq!(
        canceled_count, 1,
        "Expiration cancellation must dispatch exactly once across deferred retries",
    );
}

#[rstest]
fn test_check_instrument_expiration_idempotent_after_processed(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let venue = "OPRA";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let option = InstrumentAny::OptionContract(option_contract(
        InstrumentId::from("SPX.OPRA"),
        venue,
        expiration_ns,
        OptionKind::Call,
        SettlementType::Cash,
    ));
    let underlying = InstrumentAny::IndexInstrument(underlying_index(venue));

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_instrument(underlying.clone())
        .unwrap();
    cache
        .borrow_mut()
        .add_index_price(IndexPriceUpdate::new(
            underlying.id(),
            Price::from("160.00"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();

    let _position = open_long_option_position(
        &cache,
        &option,
        account_id,
        Quantity::from(1),
        Price::from("5.00"),
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(expiration_ns);

    let mut engine = OrderMatchingEngine::new(
        option,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache,
        OrderMatchingEngineConfig::default(),
    );

    engine.iterate(expiration_ns, AggressorSide::NoAggressor);

    let fills_first: usize = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .filter(|e| matches!(e, OrderEventAny::Filled(_)))
        .count();
    assert!(fills_first >= 1, "First iterate must emit settlement fill");

    clear_order_event_handler_messages(&order_event_handler);

    // Drive iterate again past the expiration; expiration_processed should gate it.
    engine.iterate(
        UnixNanos::from(expiration_ns.as_u64() + 1),
        AggressorSide::NoAggressor,
    );

    let fills_second: usize = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .filter(|e| matches!(e, OrderEventAny::Filled(_)))
        .count();
    assert_eq!(
        fills_second, 0,
        "Second iterate must be a no-op once expiration_processed is set"
    );
}

#[rstest]
fn test_instrument_close_price_used_on_contract_expiration(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let activation = UnixNanos::from(
        u64::try_from(utc_timestamp(2021, 9, 10, 0, 0, 0).as_nanosecond()).unwrap(),
    );
    let expiration_ns = UnixNanos::from(
        u64::try_from(utc_timestamp(2099, 12, 17, 0, 0, 0).as_nanosecond()).unwrap(),
    );
    let instrument =
        InstrumentAny::FuturesContract(futures_contract_es(Some(activation), Some(expiration_ns)));

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock
        .borrow_mut()
        .set_time(UnixNanos::from(activation.as_u64() + 1));

    let fee_model =
        FeeModelAny::Fixed(FixedFeeModel::new(Money::new(0.0, Currency::USD()), None).unwrap());
    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        fee_model.into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig {
            use_position_ids: true,
            ..Default::default()
        },
    );

    let opening_ask = OrderBookDeltaTestBuilder::new(instrument.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("4501.00"),
            Quantity::from(10),
            1,
        ))
        .build();
    engine.process_order_book_delta(&opening_ask).unwrap();

    let mut buy_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .client_order_id(ClientOrderId::from("OPEN-1"))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(buy_order.clone(), None, None, false)
        .unwrap();
    engine.process_order(&mut buy_order, account_id);

    let mut opening_fill = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .expect("Expected opening fill");
    opening_fill.position_id = Some(PositionId::from("P-001"));
    let position = Position::new(&instrument, opening_fill);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    clear_order_event_handler_messages(&order_event_handler);

    let close_price = Price::from("4550.00");
    let close = InstrumentClose::new(
        instrument.id(),
        close_price,
        InstrumentCloseType::ContractExpired,
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_instrument_close(close);

    let fill = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) if f.client_order_id.as_str().starts_with("EXPIRATION-") => {
                Some(f)
            }
            _ => None,
        })
        .expect("Expected expiration fill at the instrument close price");
    assert_eq!(fill.last_px, close_price);
    let _ = position;
}

fn es_futures_engine(
    cache: &Rc<RefCell<Cache>>,
    expiration_ns: UnixNanos,
    now: UnixNanos,
) -> (CachingEngine, InstrumentAny) {
    let activation = UnixNanos::from(
        u64::try_from(utc_timestamp(2021, 9, 10, 0, 0, 0).as_nanosecond()).unwrap(),
    );
    let instrument =
        InstrumentAny::FuturesContract(futures_contract_es(Some(activation), Some(expiration_ns)));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(now);

    let engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let engine = CachingEngine {
        engine,
        cache: cache.clone(),
    };

    (engine, instrument)
}

fn es_book_delta(instrument_id: InstrumentId, side: OrderSide, price: &str) -> OrderBookDelta {
    let order_id = if side == OrderSide::Buy { 1 } else { 2 };
    OrderBookDeltaTestBuilder::new(instrument_id)
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            side,
            Price::from(price),
            Quantity::from(10),
            order_id,
        ))
        .build()
}

fn es_contract_expired(instrument_id: InstrumentId) -> InstrumentClose {
    InstrumentClose::new(
        instrument_id,
        Price::from("4550.00"),
        InstrumentCloseType::ContractExpired,
        UnixNanos::from(2),
        UnixNanos::from(2),
    )
}

fn event_summaries(events: &[OrderEventAny]) -> Vec<(OrderEventType, ClientOrderId)> {
    events
        .iter()
        .map(|event| (event.event_type(), event.client_order_id()))
        .collect()
}

#[rstest]
fn test_process_order_rejects_order_after_early_contract_expired_close(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let expiration_ns = UnixNanos::from(
        u64::try_from(utc_timestamp(2099, 12, 17, 0, 0, 0).as_nanosecond()).unwrap(),
    );
    let now = UnixNanos::from(
        u64::try_from(utc_timestamp(2021, 9, 11, 0, 0, 0).as_nanosecond()).unwrap(),
    );
    let (mut engine, instrument) = es_futures_engine(&cache, expiration_ns, now);
    let instrument_id = instrument.id();
    engine
        .process_order_book_delta(&es_book_delta(instrument_id, OrderSide::Sell, "4501.00"))
        .unwrap();
    engine.process_instrument_close(es_contract_expired(instrument_id));
    clear_order_event_handler_messages(&order_event_handler);

    let client_order_id = ClientOrderId::from("AFTER-CLOSE-1");
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);

    let events = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(
        event_summaries(&events),
        vec![(OrderEventType::Rejected, client_order_id)]
    );

    let OrderEventAny::Rejected(rejected) = &events[0] else {
        panic!("Expected rejection, received {events:?}");
    };

    assert_eq!(
        rejected.reason,
        Ustr::from(&format!("Contract {instrument_id} has expired"))
    );
}

#[rstest]
fn test_oto_child_released_by_contract_expired_close_is_rejected(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let expiration_ns = UnixNanos::from(
        u64::try_from(utc_timestamp(2099, 12, 17, 0, 0, 0).as_nanosecond()).unwrap(),
    );
    let now = UnixNanos::from(
        u64::try_from(utc_timestamp(2021, 9, 11, 0, 0, 0).as_nanosecond()).unwrap(),
    );
    let (mut engine, instrument) = es_futures_engine(&cache, expiration_ns, now);
    let instrument_id = instrument.id();
    engine
        .process_order_book_delta(&es_book_delta(instrument_id, OrderSide::Sell, "4501.00"))
        .unwrap();
    engine
        .process_order_book_delta(&es_book_delta(instrument_id, OrderSide::Buy, "4499.00"))
        .unwrap();

    let parent_id = ClientOrderId::from("OTO-PARENT-1");
    let child_id = ClientOrderId::from("OTO-CHILD-1");
    let mut parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .price(Price::from("4500.00"))
        .quantity(Quantity::from(1))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .client_order_id(parent_id)
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(1))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![parent_id])
        .parent_order_id(parent_id)
        .client_order_id(child_id)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(child, None, None, false)
        .unwrap();
    engine.process_order(&mut parent, account_id);

    // Make the resting parent marketable while paused so the contract close matches it
    engine.process_status(MarketStatusAction::Pause);
    engine
        .process_order_book_delta(&es_book_delta(instrument_id, OrderSide::Sell, "4500.00"))
        .unwrap();
    engine.process_status(MarketStatusAction::Trading);
    clear_order_event_handler_messages(&order_event_handler);

    engine.process_instrument_close(es_contract_expired(instrument_id));

    let events = get_order_event_handler_messages(&order_event_handler);
    let child_events: Vec<OrderEventType> = events
        .iter()
        .filter(|event| event.client_order_id() == child_id)
        .map(OrderEventAny::event_type)
        .collect();
    assert!(
        events.iter().any(|event| matches!(
            event,
            OrderEventAny::Filled(fill) if fill.client_order_id == parent_id
        )),
        "Expected the parent to fill during close processing, received {events:?}"
    );
    assert_eq!(child_events, vec![OrderEventType::Rejected]);
}

#[rstest]
fn test_oco_leg_submitted_after_expiration_is_rejected_once(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let expiration_ns = UnixNanos::from(
        u64::try_from(utc_timestamp(2021, 12, 17, 0, 0, 0).as_nanosecond()).unwrap(),
    );
    let now = UnixNanos::from(expiration_ns.as_u64() + 1);
    let (mut engine, instrument) = es_futures_engine(&cache, expiration_ns, now);
    let instrument_id = instrument.id();

    let leg_a_id = ClientOrderId::from("OCO-LEG-A");
    let leg_b_id = ClientOrderId::from("OCO-LEG-B");
    let mut leg_a = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .price(Price::from("4400.00"))
        .quantity(Quantity::from(1))
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![leg_b_id])
        .client_order_id(leg_a_id)
        .submit(true)
        .build();
    let leg_b = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .price(Price::from("4600.00"))
        .quantity(Quantity::from(1))
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![leg_a_id])
        .client_order_id(leg_b_id)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(leg_b, None, None, false)
        .unwrap();

    engine.process_order(&mut leg_a, account_id);

    let events = get_order_event_handler_messages(&order_event_handler);
    assert_eq!(
        event_summaries(&events),
        vec![
            (OrderEventType::Canceled, leg_b_id),
            (OrderEventType::Rejected, leg_a_id),
        ]
    );
}

#[rstest]
fn test_check_instrument_expiration_restored_position_closes_without_prior_order(
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let instrument = InstrumentAny::FuturesContract(futures_contract_es(
        Some(UnixNanos::from(1)),
        Some(expiration_ns),
    ));

    // Simulate a position restored from a cache database: the opening order and
    // position exist in the cache, but no order was processed by this engine in
    // the current session, so the engine has no indexed account ID.
    let position = open_long_option_position_with_ids(
        &cache,
        &instrument,
        account_id,
        Quantity::from(1),
        Price::from("4500.00"),
        ClientOrderId::from("RESTORED-1"),
        VenueOrderId::from("RESTORED-1"),
        PositionId::from("P-RESTORED-1"),
        TradeId::from("RESTORED-1"),
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock
        .borrow_mut()
        .set_time(UnixNanos::from(expiration_ns.as_u64() + 1));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        cache,
        OrderMatchingEngineConfig {
            use_position_ids: true,
            ..Default::default()
        },
    );

    let close_price = Price::from("4550.00");
    let close = InstrumentClose::new(
        instrument.id(),
        close_price,
        InstrumentCloseType::ContractExpired,
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_instrument_close(close);

    let messages = get_order_event_handler_messages(&order_event_handler);
    let accepted = messages
        .iter()
        .find_map(|e| match e {
            OrderEventAny::Accepted(a) if a.client_order_id.as_str().starts_with("EXPIRATION-") => {
                Some(a)
            }
            _ => None,
        })
        .expect("Expected OrderAccepted for the EXPIRATION close order");
    assert_eq!(accepted.account_id, account_id);

    let fill = messages
        .iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) if f.client_order_id.as_str().starts_with("EXPIRATION-") => {
                Some(f)
            }
            _ => None,
        })
        .expect("Expected OrderFilled for the EXPIRATION close order");
    assert_eq!(fill.account_id, account_id);
    assert_eq!(fill.order_side, OrderSide::Sell);
    assert_eq!(fill.last_qty, position.quantity);
    assert_eq!(fill.last_px, close_price);

    // The matching engine emits the closing events; the position record is
    // updated downstream by the execution engine. Applying the emitted fill
    // proves the event stream closes the restored position.
    let mut closed_position = position;
    closed_position.apply(fill);
    assert!(closed_position.is_closed());
}

#[rstest]
fn test_binary_option_pending_resolution_then_instrument_close_settles_position(
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let instrument = InstrumentAny::BinaryOption(binary_option());
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    let activation_ns = instrument.activation_ns().unwrap();
    let expiration_ns = instrument.expiration_ns().unwrap();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock
        .borrow_mut()
        .set_time(UnixNanos::from(activation_ns.as_u64() + 1));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock.clone(),
        cache.clone(),
        OrderMatchingEngineConfig {
            use_position_ids: true,
            ..Default::default()
        },
    );

    let opening_ask = OrderBookDeltaTestBuilder::new(instrument.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("0.400"),
            Quantity::from("10.00"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&opening_ask).unwrap();

    let mut opening_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.00"))
        .client_order_id(ClientOrderId::from("OPEN-BO-1"))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(opening_order.clone(), None, None, false)
        .unwrap();
    engine.process_order(&mut opening_order, account_id);

    let mut opening_fill = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .expect("expected opening fill");
    opening_fill.position_id = Some(PositionId::from("P-BO-1"));
    let position = Position::new(&instrument, opening_fill);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    clear_order_event_handler_messages(&order_event_handler);

    let mut resting_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("0.050"))
        .quantity(Quantity::from("1.00"))
        .client_order_id(ClientOrderId::from("REST-BO-1"))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(resting_order.clone(), None, None, false)
        .unwrap();
    engine.process_order(&mut resting_order, account_id);

    clear_order_event_handler_messages(&order_event_handler);

    clock
        .borrow_mut()
        .set_time(UnixNanos::from(expiration_ns.as_u64() + 1));

    let mut probe_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("0.050"))
        .quantity(Quantity::from("1.00"))
        .client_order_id(ClientOrderId::from("PROBE-BO-1"))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(probe_order.clone(), None, None, false)
        .unwrap();
    engine.process_order(&mut probe_order, account_id);

    let events = get_order_event_handler_messages(&order_event_handler);
    assert!(
        events.iter().any(|event| matches!(
            event,
            OrderEventAny::Canceled(c) if c.client_order_id == ClientOrderId::from("REST-BO-1")
        )),
        "expected resting order cancellation when entering pending resolution"
    );
    let reject = events
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Rejected(rejected)
                if rejected.client_order_id == ClientOrderId::from("PROBE-BO-1") =>
            {
                Some(rejected)
            }
            _ => None,
        })
        .expect("expected rejection for probe order submitted after expiry");
    assert!(
        reject.reason.contains("pending resolution"),
        "expected pending resolution rejection, found: {}",
        reject.reason,
    );

    clear_order_event_handler_messages(&order_event_handler);
    let close = InstrumentClose::new(
        instrument.id(),
        Price::from("1.000"),
        InstrumentCloseType::ContractExpired,
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_instrument_close(close);

    let settlement_fill = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill)
                if fill.client_order_id.as_str().starts_with("EXPIRATION-") =>
            {
                Some(fill)
            }
            _ => None,
        })
        .expect("expected settlement fill from instrument close");
    assert_eq!(settlement_fill.last_px, Price::from("1.000"));
    let _ = position;
}

#[rstest]
fn test_binary_option_expiration_check_uses_engine_clock_not_order_ts_init(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let instrument = InstrumentAny::BinaryOption(binary_option());
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    let activation_ns = instrument.activation_ns().unwrap();
    let expiration_ns = instrument.expiration_ns().unwrap();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock
        .borrow_mut()
        .set_time(UnixNanos::from(activation_ns.as_u64() + 1));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig {
            use_position_ids: true,
            ..Default::default()
        },
    );

    let opening_ask = OrderBookDeltaTestBuilder::new(instrument.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("0.400"),
            Quantity::from("10.00"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&opening_ask).unwrap();

    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.00"))
        .client_order_id(ClientOrderId::from("CLOCK-NOT-TSINIT"))
        .ts_init(UnixNanos::from(expiration_ns.as_u64() + 100))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    engine.process_order(&mut order, account_id);

    let events = get_order_event_handler_messages(&order_event_handler);
    assert!(
        events.iter().any(|event| matches!(
            event,
            OrderEventAny::Filled(fill)
                if fill.client_order_id == ClientOrderId::from("CLOCK-NOT-TSINIT")
        )),
        "order.ts_init should not cause expiry rejection when engine clock is still pre-expiry",
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            OrderEventAny::Rejected(rejected)
                if rejected.client_order_id == ClientOrderId::from("CLOCK-NOT-TSINIT")
        )),
        "pre-expiry submission should not be rejected solely because order.ts_init is later",
    );
}

#[rstest]
fn test_crypto_option_cash_settlement(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let venue = "DERIBIT";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let strike = Price::from("50000.00");
    let option = InstrumentAny::CryptoOption(crypto_option_call_btc(venue, expiration_ns, strike));
    let underlying = InstrumentAny::IndexInstrument(underlying_index_btc(venue));

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_instrument(underlying.clone())
        .unwrap();

    // ITM call: spot 51000 > strike 50000 -> cash payout 1000.00
    cache
        .borrow_mut()
        .add_index_price(IndexPriceUpdate::new(
            underlying.id(),
            Price::from("51000.00"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();

    let position = open_long_option_position(
        &cache,
        &option,
        account_id,
        Quantity::from("1"),
        Price::from("100.00"),
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(expiration_ns);
    let mut engine = OrderMatchingEngine::new(
        option.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    engine.iterate(expiration_ns, AggressorSide::NoAggressor);

    let client_order_id = settlement_client_order_id(&cache, &format!("EXPIRATION_{venue}_CASH"));
    let settlement_fill = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) if f.client_order_id == client_order_id => Some(f),
            _ => None,
        })
        .expect("Expected CryptoOption cash settlement fill");

    assert_eq!(settlement_fill.instrument_id, option.id());
    assert_eq!(settlement_fill.order_side, OrderSide::Sell);
    assert_eq!(settlement_fill.last_qty, position.quantity);
    assert_eq!(settlement_fill.last_px, Price::from("1000.00"));
    assert_eq!(settlement_fill.position_id, Some(position.id));
}

#[rstest]
#[case::call(OptionKind::Call, "51000.00", "0.0196")]
#[case::put(OptionKind::Put, "49000.00", "0.0204")]
fn test_inverse_crypto_option_cash_settlement_in_premium_units(
    account_id: AccountId,
    #[values(false, true)] use_index: bool,
    #[case] option_kind: OptionKind,
    #[case] spot: &str,
    #[case] expected_px: &str,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let venue = "DERIBIT";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let mut option = crypto_option_call_btc(venue, expiration_ns, Price::from("50000.00"));
    option.option_kind = option_kind;
    option.is_inverse = true;
    option.quote_currency = Currency::BTC();
    option.settlement_currency = Currency::BTC();
    option.price_precision = 4;
    option.price_increment = Price::from("0.0001");

    let underlying = if use_index {
        InstrumentAny::IndexInstrument(underlying_index_btc(venue))
    } else {
        InstrumentAny::CryptoPerpetual(btcusd_inverse_perp(
            2,
            0,
            Price::from("0.01"),
            Quantity::from(1),
        ))
    };

    option.underlying_instrument_id = Some(underlying.id());
    let option = InstrumentAny::CryptoOption(option);

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_instrument(underlying.clone())
        .unwrap();

    // Payout of 1000 USD points converts at spot: 1000 / 51000 (call) and 1000 / 49000 (put)
    if use_index {
        cache
            .borrow_mut()
            .add_index_price(IndexPriceUpdate::new(
                underlying.id(),
                Price::from(spot),
                1.into(),
                1.into(),
            ))
            .unwrap();
    } else {
        cache
            .borrow_mut()
            .add_trade(TradeTick::new(
                underlying.id(),
                Price::from(spot),
                Quantity::from(1),
                AggressorSide::NoAggressor,
                TradeId::from("INVERSE-REFERENCE"),
                1.into(),
                1.into(),
            ))
            .unwrap();
    }

    let position = open_long_option_position(
        &cache,
        &option,
        account_id,
        Quantity::from("1"),
        Price::from("0.0100"),
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(expiration_ns);

    let mut engine = OrderMatchingEngine::new(
        option.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    engine.iterate(expiration_ns, AggressorSide::NoAggressor);

    let client_order_id = settlement_client_order_id(&cache, &format!("EXPIRATION_{venue}_CASH"));

    let settlement_fill = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) if f.client_order_id == client_order_id => Some(f),
            _ => None,
        })
        .expect("Expected inverse CryptoOption cash settlement fill");

    assert_eq!(settlement_fill.instrument_id, option.id());
    assert_eq!(settlement_fill.order_side, OrderSide::Sell);
    assert_eq!(settlement_fill.last_qty, position.quantity);
    assert_eq!(settlement_fill.last_px, Price::from(expected_px));
    assert_eq!(settlement_fill.last_px.precision, 4);
    assert_eq!(settlement_fill.position_id, Some(position.id));
    assert_eq!(settlement_fill.currency, Currency::BTC());
    assert_eq!(
        settlement_fill.commission,
        Some(Money::zero(Currency::BTC()))
    );
}

#[rstest]
#[case::zero("0.00")]
#[case::negative("-1.00")]
fn test_inverse_crypto_option_settlement_defers_on_non_positive_spot(
    account_id: AccountId,
    #[case] invalid_spot: &str,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let venue = "DERIBIT";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let mut option = crypto_option_call_btc(venue, expiration_ns, Price::from("50000.00"));
    option.option_kind = OptionKind::Put;
    option.is_inverse = true;
    option.quote_currency = Currency::BTC();
    option.settlement_currency = Currency::BTC();
    option.price_precision = 4;
    option.price_increment = Price::from("0.0001");
    let option = InstrumentAny::CryptoOption(option);
    let underlying = InstrumentAny::IndexInstrument(underlying_index_btc(venue));

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_instrument(underlying.clone())
        .unwrap();
    cache
        .borrow_mut()
        .add_index_price(IndexPriceUpdate::new(
            underlying.id(),
            Price::from(invalid_spot),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();

    let position = open_long_option_position(
        &cache,
        &option,
        account_id,
        Quantity::from("1"),
        Price::from("0.0100"),
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(expiration_ns);

    let mut engine = OrderMatchingEngine::new(
        option,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    engine.iterate(expiration_ns, AggressorSide::NoAggressor);

    let deferred_fill_count = get_order_event_handler_messages(&order_event_handler)
        .iter()
        .filter(|event| matches!(event, OrderEventAny::Filled(_)))
        .count();
    let deferred_processed = engine.is_expiration_processed();

    cache
        .borrow_mut()
        .add_index_price(IndexPriceUpdate::new(
            underlying.id(),
            Price::from("49000.00"),
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();
    engine.iterate(
        UnixNanos::from(expiration_ns.as_u64() + 1),
        AggressorSide::NoAggressor,
    );

    let client_order_id = settlement_client_order_id(&cache, &format!("EXPIRATION_{venue}_CASH"));

    let settlement_fill = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) if f.client_order_id == client_order_id => Some(f),
            _ => None,
        })
        .expect("Expected inverse CryptoOption cash settlement fill");

    assert_eq!(deferred_fill_count, 0);
    assert!(!deferred_processed);
    assert!(engine.is_expiration_processed());
    assert_eq!(settlement_fill.last_px, Price::from("0.0204"));
    assert_eq!(settlement_fill.position_id, Some(position.id));
}

#[rstest]
fn test_capped_option_fee_uses_underlying_mid_quote(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));

    let venue = "DERIBIT";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let mut option = crypto_option_call_btc(venue, expiration_ns, Price::from("50000.00"));
    let underlying = InstrumentAny::CryptoPerpetual(btcusd_inverse_perp(
        2,
        0,
        Price::from("0.01"),
        Quantity::from(1),
    ));
    let underlying_id = underlying.id();
    cache.borrow_mut().add_instrument(underlying).unwrap();
    option.underlying_instrument_id = Some(underlying_id);
    let option = InstrumentAny::CryptoOption(option);

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_quote(QuoteTick::new(
            underlying_id,
            Price::from("49990.00"),
            Price::from("50010.00"),
            Quantity::from(1),
            Quantity::from(1),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();

    let fee_model = FeeModelAny::CappedOption(
        CappedOptionFeeModel::new(dec!(0.0001), dec!(0.0003), None).unwrap(),
    );
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let engine = OrderMatchingEngine::new(
        option.clone(),
        1,
        FillModelHandle::default(),
        fee_model.into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );
    let mut engine = CachingEngine { engine, cache };

    let ask = OrderBookDeltaTestBuilder::new(option.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("200.00"),
            Quantity::from("1.0"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&ask).unwrap();

    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(option.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .client_order_id(ClientOrderId::from("DERIBIT-FEE-MID-QUOTE"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);

    let fill = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill)
                if fill.client_order_id == ClientOrderId::from("DERIBIT-FEE-MID-QUOTE") =>
            {
                Some(fill)
            }
            _ => None,
        })
        .expect("expected option fill");
    let commission = fill.commission.expect("expected commission");

    assert_eq!(commission.currency, Currency::USD());
    assert_eq!(commission.as_decimal(), dec!(15.00));
}

#[rstest]
fn test_capped_option_fee_uses_option_greeks_underlying_price(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));

    let venue = "DERIBIT";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let mut option = crypto_option_call_btc(venue, expiration_ns, Price::from("50000.00"));
    option.underlying_instrument_id = None;
    let option = InstrumentAny::CryptoOption(option);

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_trade(TradeTick::new(
            InstrumentId::from("BTC.DERIBIT"),
            Price::from("30000.00"),
            Quantity::from(1),
            AggressorSide::NoAggressor,
            TradeId::from("UNTYPED-REFERENCE"),
            1.into(),
            1.into(),
        ))
        .unwrap();
    cache.borrow_mut().add_option_greeks(OptionGreeks {
        instrument_id: option.id(),
        underlying_price: Some(50000.0),
        ts_event: UnixNanos::from(1),
        ts_init: UnixNanos::from(1),
        ..Default::default()
    });

    let fee_model = FeeModelAny::CappedOption(
        CappedOptionFeeModel::new(dec!(0.0001), dec!(0.0003), None).unwrap(),
    );
    let clock = Rc::new(RefCell::new(VirtualClock::new()));

    let engine = OrderMatchingEngine::new(
        option.clone(),
        1,
        FillModelHandle::default(),
        fee_model.into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );
    let mut engine = CachingEngine { engine, cache };

    let ask = OrderBookDeltaTestBuilder::new(option.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("200.00"),
            Quantity::from("1.0"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&ask).unwrap();

    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(option.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .client_order_id(ClientOrderId::from("DERIBIT-FEE-OPTION-GREEKS"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);

    let fill = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill)
                if fill.client_order_id == ClientOrderId::from("DERIBIT-FEE-OPTION-GREEKS") =>
            {
                Some(fill)
            }
            _ => None,
        })
        .expect("expected option fill");
    let commission = fill.commission.expect("expected commission");

    assert_eq!(commission.currency, Currency::USD());
    assert_eq!(commission.as_decimal(), dec!(15.00));
}

#[rstest]
#[case::currency_mismatch(
    Currency::EUR(),
    Price::from("5000.00"),
    "Underlying price is required"
)]
#[case::negative_futures(
    Currency::USD(),
    Price::from("-20.00"),
    "Underlying price must be non-negative"
)]
#[case::undefined(
    Currency::USD(),
    Price::from_raw(PRICE_UNDEF, 0),
    "Underlying price must be defined"
)]
fn test_capped_option_fee_invalid_reference_preserves_liquidity(
    account_id: AccountId,
    #[case] currency: Currency,
    #[case] reference_price: Price,
    #[case] rejection_reason: &str,
    #[values(
        (OrderType::Market, false),
        (OrderType::Market, true),
        (OrderType::MarketToLimit, false),
        (OrderType::MarketToLimit, true),
        (OrderType::Limit, false),
        (OrderType::StopMarket, false),
    )]
    order_config: (OrderType, bool),
    #[values(false, true)] deferred: bool,
) {
    let (order_type, use_market_order_acks) = order_config;
    let mut cache = Cache::default();
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let mut underlying = futures_contract_es(Some(0.into()), Some(expiration_ns));
    let underlying_id = underlying.id;
    underlying.currency = currency;
    let option = InstrumentAny::OptionContract(option_contract(
        underlying_id,
        "GLBX",
        expiration_ns,
        OptionKind::Call,
        SettlementType::Cash,
    ));
    let option_id = option.id();
    cache.add_instrument(option.clone()).unwrap();
    cache
        .add_instrument(InstrumentAny::FuturesContract(underlying.clone()))
        .unwrap();
    cache.add_option_greeks(OptionGreeks {
        instrument_id: option_id,
        underlying_price: Some(4000.0),
        ts_event: 1.into(),
        ts_init: 1.into(),
        ..Default::default()
    });

    cache
        .add_trade(TradeTick::new(
            underlying_id,
            reference_price,
            Quantity::from(1),
            AggressorSide::NoAggressor,
            TradeId::from("INVALID-REFERENCE"),
            1.into(),
            1.into(),
        ))
        .unwrap();

    let cache = Rc::new(RefCell::new(cache));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let fee_model = FeeModelAny::CappedOption(
        CappedOptionFeeModel::new(dec!(0.0001), dec!(0.0003), None).unwrap(),
    );

    let engine = OrderMatchingEngine::new(
        option,
        1,
        FillModelHandle::default(),
        fee_model.into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Cash,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig {
            liquidity_consumption: true,
            use_market_order_acks,
            ..Default::default()
        },
    );

    let mut engine = CachingEngine { engine, cache };
    let pending = Rc::new(RefCell::new(Vec::new()));
    if deferred {
        let events = pending.clone();
        engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
    }

    let drain_pending = || {
        for event in pending.take() {
            msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), event);
        }
    };

    let ask_price = Price::from("200.00");
    let ask_qty = Quantity::from(1);
    let ask = OrderBookDeltaTestBuilder::new(option_id)
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(OrderSide::Sell, ask_price, ask_qty, 1))
        .build();
    engine.process_order_book_delta(&ask).unwrap();

    let mut order_builder = OrderTestBuilder::new(order_type);
    order_builder
        .instrument_id(option_id)
        .side(OrderSide::Buy)
        .quantity(ask_qty)
        .client_order_id(ClientOrderId::from("INVALID-FEE-REFERENCE"))
        .submit(!deferred || order_type != OrderType::StopMarket);
    if order_type == OrderType::Limit {
        order_builder
            .price(ask_price)
            .time_in_force(TimeInForce::Ioc);
    }

    if order_type == OrderType::StopMarket {
        order_builder
            .trigger_price(Price::from("210.00"))
            .trigger_type(TriggerType::Default);
    }

    let mut first_order = order_builder.build();
    engine.process_order(&mut first_order, account_id);
    if order_type == OrderType::StopMarket {
        let order_id = first_order.client_order_id();
        assert!(engine.order_exists(order_id));
        engine.trigger_stop_order(order_id);
    }

    let first_rested = engine.order_exists(first_order.client_order_id());
    drain_pending();
    let first_events = get_order_event_handler_messages(&order_event_handler);
    let first_status = engine
        .cache
        .borrow()
        .order(&first_order.client_order_id())
        .unwrap()
        .status();

    underlying.currency = Currency::USD();
    engine
        .cache
        .borrow_mut()
        .add_instrument(InstrumentAny::FuturesContract(underlying))
        .unwrap();
    engine
        .cache
        .borrow_mut()
        .add_trade(TradeTick::new(
            underlying_id,
            Price::from("6000.00"),
            Quantity::from(1),
            AggressorSide::NoAggressor,
            TradeId::from("VALID-REFERENCE"),
            2.into(),
            2.into(),
        ))
        .unwrap();

    clear_order_event_handler_messages(&order_event_handler);
    let mut next_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(option_id)
        .side(OrderSide::Buy)
        .quantity(ask_qty)
        .time_in_force(TimeInForce::Fok)
        .client_order_id(ClientOrderId::from("VALID-FEE-REFERENCE"))
        .submit(true)
        .build();
    engine.process_order(&mut next_order, account_id);
    drain_pending();

    assert!(!first_rested, "Invalid fee reference must prevent resting");

    if use_market_order_acks || matches!(order_type, OrderType::Limit | OrderType::StopMarket) {
        assert_eq!(first_status, OrderStatus::Canceled, "{first_events:?}");

        let [
            OrderEventAny::Accepted(accepted),
            OrderEventAny::Canceled(canceled),
        ] = first_events.as_slice()
        else {
            panic!("Expected acceptance and cancellation, received {first_events:?}");
        };

        assert_eq!(canceled.account_id, Some(accepted.account_id));
    } else {
        assert_eq!(first_status, OrderStatus::Rejected, "{first_events:?}");

        let [OrderEventAny::Rejected(rejected)] = first_events.as_slice() else {
            panic!("Expected one rejection, received {first_events:?}");
        };

        assert_eq!(rejected.reason.as_str(), rejection_reason);
    }

    let next_events = get_order_event_handler_messages(&order_event_handler);

    let Some(OrderEventAny::Filled(fill)) = next_events.last() else {
        panic!("Expected a fill using the original quote, received {next_events:?}");
    };

    assert_eq!(fill.client_order_id, next_order.client_order_id());
    assert_eq!(fill.last_qty, ask_qty);
    assert_eq!(fill.last_px, ask_price);
    assert_eq!(
        fill.commission,
        Some(Money::from_decimal(dec!(1.80), Currency::USD()).unwrap())
    );
}

#[rstest]
fn test_option_cash_settlement_uses_instrument_close_price(account_id: AccountId) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());

    let venue = "OPRA";
    let expiration_ns = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let option = InstrumentAny::OptionContract(option_contract(
        InstrumentId::from("SPX.OPRA"),
        venue,
        expiration_ns,
        OptionKind::Call,
        SettlementType::Cash,
    ));
    let underlying = InstrumentAny::IndexInstrument(underlying_index(venue));

    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_instrument(underlying.clone())
        .unwrap();

    cache
        .borrow_mut()
        .add_index_price(IndexPriceUpdate::new(
            underlying.id(),
            Price::from("160.00"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();

    let _position = open_long_option_position(
        &cache,
        &option,
        account_id,
        Quantity::from(1),
        Price::from("5.00"),
    );

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(expiration_ns);

    let mut engine = OrderMatchingEngine::new(
        option.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        clock,
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let close_price = Price::from("7.50");
    engine.process_instrument_close(InstrumentClose::new(
        option.id(),
        close_price,
        InstrumentCloseType::ContractExpired,
        expiration_ns,
        expiration_ns,
    ));

    let client_order_id = settlement_client_order_id(&cache, &format!("EXPIRATION_{venue}_CASH"));
    let settlement_fill = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .find_map(|e| match e {
            OrderEventAny::Filled(f) if f.client_order_id == client_order_id => Some(f),
            _ => None,
        })
        .expect("Expected cash settlement fill");
    assert_eq!(settlement_fill.last_px, close_price);
}

#[rstest]
#[case(OrderSide::Buy, "1010.00", "1010.01")]
#[case(OrderSide::Sell, "1000.00", "999.99")]
fn test_l1_market_order_slips_remainder_through_next_tick(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] side: OrderSide,
    #[case] top_of_book_px: &str,
    #[case] slip_px: &str,
) {
    let mut engine = get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, None);

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1000.00"),
        Price::from("1010.00"),
        Quantity::from("0.500"),
        Quantity::from("0.500"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);

    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .quantity(Quantity::from("1.500"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut market_order, account_id);

    let fills: Vec<OrderFilled> = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 2);
    assert_eq!(fills[0].last_px, Price::from(top_of_book_px));
    assert_eq!(fills[0].last_qty, Quantity::from("0.500"));
    assert_eq!(fills[1].last_px, Price::from(slip_px));
    assert_eq!(fills[1].last_qty, Quantity::from("1.000"));
}

// The ETHUSDT stub limits prices to [1.00, 15000.00]
#[rstest]
#[case::sell_at_min_price(OrderSide::Sell, "1.00")]
#[case::buy_at_max_price(OrderSide::Buy, "15000.00")]
fn test_l1_market_order_slip_stays_within_price_limits(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] side: OrderSide,
    #[case] top_of_book_px: &str,
) {
    let mut engine = get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, None);

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1.00"),
        Price::from("15000.00"),
        Quantity::from("0.500"),
        Quantity::from("0.500"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);

    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .quantity(Quantity::from("1.500"))
        .submit(true)
        .build();
    engine.process_order(&mut market_order, account_id);

    let fills: Vec<(Price, Quantity)> = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(f) => Some((f.last_px, f.last_qty)),
            _ => None,
        })
        .collect();

    assert_eq!(
        fills,
        vec![(Price::from(top_of_book_px), Quantity::from("0.500"))]
    );
}

#[rstest]
#[case::sell_at_min_price(OrderSide::Sell, "1.00")]
#[case::buy_at_max_price(OrderSide::Buy, "15000.00")]
fn test_l1_prob_slippage_stays_within_price_limits(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] side: OrderSide,
    #[case] top_of_book_px: &str,
) {
    let fill_model = FillModelAny::Default(DefaultFillModel::new(1.0, 1.0, Some(42)).unwrap());
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        fill_model.into(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Cash,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1.00"),
        Price::from("15000.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);

    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();
    cache_order(&cache, &market_order);
    engine.process_order(&mut market_order, account_id);

    let fills: Vec<(Price, Quantity)> = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(f) => Some((f.last_px, f.last_qty)),
            _ => None,
        })
        .collect();

    assert_eq!(
        fills,
        vec![(Price::from(top_of_book_px), Quantity::from("1.000"))]
    );
}

#[rstest]
#[case::existing("1.500", "1.000", "0.500")]
#[case::lower("2", "1.250", "0.750")]
#[case::equal("2.000", "1.250", "0.750")]
fn test_reduce_only_l1_market_order_slip_caps_remaining_position(
    #[case] quantity: &str,
    #[case] position_quantity: &str,
    #[case] remainder: &str,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    cache
        .borrow_mut()
        .add_instrument(instrument_eth_usdt.clone())
        .unwrap();
    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    let position_id = PositionId::new(
        format!(
            "{}-{}",
            instrument_eth_usdt.id(),
            StrategyId::test_default()
        )
        .as_str(),
    );
    let opening_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(position_quantity))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-OPEN"))
        .build();
    let opening_fill = build_order_filled(
        opening_order.trader_id(),
        opening_order.strategy_id(),
        opening_order.instrument_id(),
        opening_order.client_order_id(),
        VenueOrderId::from("V-OPEN"),
        account_id,
        TradeId::new("E-OPEN"),
        opening_order.order_side(),
        opening_order.order_type(),
        opening_order.quantity(),
        Price::from("1000.00"),
        instrument_eth_usdt.quote_currency(),
        LiquiditySide::Taker,
        Some(position_id),
        None,
    );
    let position = Position::new(&instrument_eth_usdt, opening_fill);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1000.00"),
        Price::from("1010.00"),
        Quantity::from("0.500"),
        Quantity::from("0.500"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-RO");
    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from(quantity))
        .client_order_id(client_order_id)
        .reduce_only(true)
        .submit(true)
        .build();
    engine.process_order(&mut market_order, account_id);

    let messages = get_order_event_handler_messages(&order_event_handler);
    let fills: Vec<OrderFilled> = messages
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id == client_order_id => {
                Some(fill.clone())
            }
            _ => None,
        })
        .collect();
    let updated = messages
        .iter()
        .find_map(|event| match event {
            OrderEventAny::Updated(updated) if updated.client_order_id == client_order_id => {
                Some(updated)
            }
            _ => None,
        })
        .expect("Expected reduce-only order quantity update");

    assert_eq!(fills.len(), 2);
    assert_eq!(fills[0].last_px, Price::from("1000.00"));
    assert_eq!(fills[0].last_qty, Quantity::from("0.500"));
    assert_eq!(fills[1].last_px, Price::from("999.99"));
    assert_eq!(
        fills[1].last_qty.as_decimal(),
        Quantity::from(remainder).as_decimal()
    );
    assert_eq!(
        updated.quantity.as_decimal(),
        Quantity::from(position_quantity).as_decimal()
    );

    let cache_ref = cache.borrow();
    let order = cache_ref
        .order(&client_order_id)
        .expect("Expected reduce-only order in cache");
    assert_eq!(
        order.quantity().as_decimal(),
        Quantity::from(position_quantity).as_decimal()
    );
    assert_eq!(
        order.filled_qty().as_decimal(),
        Quantity::from(position_quantity).as_decimal()
    );
    assert_eq!(order.status(), OrderStatus::Filled);
}

#[rstest]
#[case(OrderSide::Buy, "1010.00")]
#[case(OrderSide::Sell, "1000.00")]
fn test_l1_market_order_slip_respects_protection_boundary(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] side: OrderSide,
    #[case] top_of_book_px: &str,
) {
    // Protection points = 0 puts the boundary at top-of-book; the slipped tick exceeds it
    let config = OrderMatchingEngineConfig::builder()
        .price_protection_points(0_u32)
        .build();
    let mut engine =
        get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1000.00"),
        Price::from("1010.00"),
        Quantity::from("0.500"),
        Quantity::from("0.500"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);

    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .quantity(Quantity::from("1.500"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut market_order, account_id);

    let fills: Vec<OrderFilled> = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].last_px, Price::from(top_of_book_px));
    assert_eq!(fills[0].last_qty, Quantity::from("0.500"));
}

#[rstest]
#[case(OrderSide::Buy, "1010.00", "1010.01")]
#[case(OrderSide::Sell, "1000.00", "999.99")]
fn test_l1_market_order_slip_allowed_at_protection_boundary(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
    #[case] side: OrderSide,
    #[case] top_of_book_px: &str,
    #[case] slip_px: &str,
) {
    // Protection points = 1 puts the boundary exactly at the slipped tick;
    // the strict-inequality check must allow the fill at equality.
    let config = OrderMatchingEngineConfig::builder()
        .price_protection_points(1_u32)
        .build();
    let mut engine =
        get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1000.00"),
        Price::from("1010.00"),
        Quantity::from("0.500"),
        Quantity::from("0.500"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);

    let mut market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .quantity(Quantity::from("1.500"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut market_order, account_id);

    let fills: Vec<OrderFilled> = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 2);
    assert_eq!(fills[0].last_px, Price::from(top_of_book_px));
    assert_eq!(fills[0].last_qty, Quantity::from("0.500"));
    assert_eq!(fills[1].last_px, Price::from(slip_px));
    assert_eq!(fills[1].last_qty, Quantity::from("1.000"));
}

#[rstest]
#[case::initialized_without_acks(OrderStatus::Initialized, false)]
#[case::initialized_with_acks(OrderStatus::Initialized, true)]
#[case::released_without_acks(OrderStatus::Released, false)]
#[case::released_with_acks(OrderStatus::Released, true)]
#[case::submitted_without_acks(OrderStatus::Submitted, false)]
#[case::submitted_with_acks(OrderStatus::Submitted, true)]
fn test_l1_ioc_market_order_cancels_remainder_instead_of_slipping(
    #[case] initial_status: OrderStatus,
    #[case] use_market_order_acks: bool,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // IOC must cancel the remainder before the slip path runs
    let config = OrderMatchingEngineConfig {
        use_market_order_acks,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1000.00"),
        Price::from("1010.00"),
        Quantity::from("0.500"),
        Quantity::from("0.500"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);

    let mut builder = OrderTestBuilder::new(OrderType::Market);
    builder
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.500"))
        .time_in_force(TimeInForce::Ioc)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"));

    if initial_status == OrderStatus::Submitted {
        builder.submit(true);
    }
    let mut market_order = builder.build();
    if initial_status == OrderStatus::Released {
        apply_released_status(&mut market_order, Price::from("1010.00"));
    }
    assert_eq!(market_order.status(), initial_status);
    engine.process_order(&mut market_order, account_id);

    let saved_messages = get_order_event_handler_messages(&order_event_handler);
    let fill_index = usize::from(use_market_order_acks);
    assert_eq!(saved_messages.len(), fill_index + 2);
    if use_market_order_acks {
        let OrderEventAny::Accepted(accepted) = &saved_messages[0] else {
            panic!("Expected OrderAccepted, was {:?}", saved_messages[0]);
        };
        assert_eq!(accepted.client_order_id, market_order.client_order_id());
    }
    let OrderEventAny::Filled(fill) = &saved_messages[fill_index] else {
        panic!("Expected OrderFilled, was {:?}", saved_messages[fill_index]);
    };
    assert_eq!(fill.client_order_id, market_order.client_order_id());
    assert_eq!(fill.last_px, Price::from("1010.00"));
    assert_eq!(fill.last_qty, Quantity::from("0.500"));
    let OrderEventAny::Canceled(canceled) = &saved_messages[fill_index + 1] else {
        panic!(
            "Expected OrderCanceled, was {:?}",
            saved_messages[fill_index + 1]
        );
    };
    assert_eq!(canceled.client_order_id, market_order.client_order_id());
}

fn apply_released_status(order: &mut OrderAny, released_price: Price) {
    let trader_id = order.trader_id();
    let strategy_id = order.strategy_id();
    let instrument_id = order.instrument_id();
    let client_order_id = order.client_order_id();
    order
        .apply(OrderEventAny::Emulated(build_order_emulated(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
        )))
        .unwrap();
    order
        .apply(OrderEventAny::Released(build_order_released(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            released_price,
        )))
        .unwrap();
}

#[rstest]
fn test_l1_stop_market_order_slips_remainder_after_trigger(
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
    instrument_eth_usdt: InstrumentAny,
) {
    // Trigger price below ask triggers immediately; remainder slips by one tick
    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        ..Default::default()
    };
    let mut engine =
        get_order_matching_engine(instrument_eth_usdt.clone(), None, None, None, Some(config));

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1000.00"),
        Price::from("1010.00"),
        Quantity::from("0.500"),
        Quantity::from("0.500"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);

    let mut stop_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1005.00"))
        .quantity(Quantity::from("1.500"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut stop_order, account_id);

    let fills: Vec<OrderFilled> = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 2);
    assert_eq!(fills[0].last_px, Price::from("1010.00"));
    assert_eq!(fills[0].last_qty, Quantity::from("0.500"));
    assert_eq!(fills[1].last_px, Price::from("1010.01"));
    assert_eq!(fills[1].last_qty, Quantity::from("1.000"));
}

#[rstest]
fn test_triggered_taker_stop_limit_modified_below_trigger_fills_at_book_not_trigger(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        ..Default::default()
    };
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache),
        None,
        Some(config),
    );

    for (side, price) in [(OrderSide::Buy, "1497.00"), (OrderSide::Sell, "1502.00")] {
        let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                side,
                Price::from(price),
                Quantity::from("1.000"),
                1,
            ))
            .build();
        engine_l2.process_order_book_delta(&delta).unwrap();
    }

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    // Aggressive config (limit above trigger): triggers immediately on the 1502 ask,
    // rests at 1501 as TAKER because the ask is not yet marketable.
    let mut stop_order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1500.00"))
        .price(Price::from("1501.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut stop_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    // Amend the limit below the trigger while still not marketable (ask at 1502)
    let modify = ModifyOrder::new(
        stop_order.trader_id(),
        Some(ClientId::from("CLIENT-001")),
        stop_order.strategy_id(),
        instrument_eth_usdt.id(),
        client_order_id,
        stop_order.venue_order_id(),
        None,
        Some(Price::from("1499.00")),
        None,
        UUID4::new(),
        UnixNanos::from(5),
        None,
        None,
    );
    engine_l2.process_modify(&modify, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    let ask_drop = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1499.00"),
            Quantity::from("1.000"),
            2,
        ))
        .build();
    engine_l2.process_order_book_delta(&ask_drop).unwrap();

    // The fill must occur at the book/limit price, never above the 1499 limit
    let fills: Vec<OrderFilled> = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].last_px, Price::from("1499.00"));
    assert_eq!(fills[0].liquidity_side, LiquiditySide::Taker);
}

#[rstest]
fn test_triggered_passive_stop_limit_modified_into_market_fills_as_taker(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let config = OrderMatchingEngineConfig {
        reject_stop_orders: false,
        ..Default::default()
    };
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache),
        None,
        Some(config),
    );

    for (side, price) in [(OrderSide::Buy, "1497.00"), (OrderSide::Sell, "1502.00")] {
        let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                side,
                Price::from(price),
                Quantity::from("1.000"),
                1,
            ))
            .build();
        engine_l2.process_order_book_delta(&delta).unwrap();
    }

    let client_order_id = ClientOrderId::from("O-19700101-000000-001-001-1");
    // Passive config (limit below trigger): triggers immediately, rests as MAKER
    let mut stop_order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1500.00"))
        .price(Price::from("1499.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(client_order_id)
        .submit(true)
        .build();
    engine_l2.process_order(&mut stop_order, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    // Amend the limit into the market (new limit 1503 crosses the 1502 ask)
    let modify = ModifyOrder::new(
        stop_order.trader_id(),
        Some(ClientId::from("CLIENT-001")),
        stop_order.strategy_id(),
        instrument_eth_usdt.id(),
        client_order_id,
        stop_order.venue_order_id(),
        None,
        Some(Price::from("1503.00")),
        None,
        UUID4::new(),
        UnixNanos::from(5),
        None,
        None,
    );
    engine_l2.process_modify(&modify, account_id);

    let fills: Vec<OrderFilled> = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].liquidity_side, LiquiditySide::Taker);
    assert_eq!(fills[0].last_px, Price::from("1502.00"));
}

#[rstest]
fn test_hedging_flip_across_multiple_book_levels(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let (mut engine, cache, handler) = bracket_margin_engine(
        &instrument_eth_usdt,
        account_id,
        OmsType::Hedging,
        BookType::L2_MBP,
        OrderMatchingEngineConfig::default(),
    );
    let source_id = PositionId::from("P-BOOK-FLIP-SOURCE");
    let opening_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .client_order_id(ClientOrderId::from("O-BOOK-OPEN"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2.000"))
        .build();
    let opening_fill = TestOrderEventStubs::filled(
        &opening_order,
        &instrument_eth_usdt,
        Some(TradeId::from("T-BOOK-OPEN")),
        Some(source_id),
        Some(Price::from("1500.00")),
        None,
        None,
        Some(Money::from("0 USDT")),
        None,
        Some(account_id),
    )
    .into();
    cache
        .borrow_mut()
        .add_position(
            &Position::new(&instrument_eth_usdt, opening_fill),
            OmsType::Hedging,
        )
        .unwrap();

    for (price, quantity, order_id) in [
        ("1499.00", "3.000", 1),
        ("1498.00", "1.000", 2),
        ("1497.00", "1.000", 3),
    ] {
        let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Buy,
                Price::from(price),
                Quantity::from(quantity),
                order_id,
            ))
            .build();
        engine.process_order_book_delta(&delta).unwrap();
    }

    let mut reversal = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .client_order_id(ClientOrderId::from("O-BOOK-FLIP"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("5.000"))
        .price(Price::from("1497.00"))
        .build();
    let submitted = TestOrderEventStubs::submitted(&reversal, account_id);
    reversal.apply(submitted).unwrap();
    reversal.set_position_id(Some(source_id));
    cache
        .borrow_mut()
        .add_order(reversal.clone(), Some(source_id), None, false)
        .unwrap();
    run_with_dispatch(&mut engine, deferred, |engine| {
        engine.process_order(&mut reversal, account_id);
    });

    let fills: Vec<OrderFilled> = get_order_event_handler_messages(&handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();

    let cache = cache.borrow();
    let destination_id = *cache.position_id(&reversal.client_order_id()).unwrap();
    let source = cache.position(&source_id).unwrap();
    let destination = cache.position(&destination_id).unwrap();
    let order = cache.order(&reversal.client_order_id()).unwrap();
    assert_eq!(
        fills
            .iter()
            .map(|fill| (fill.last_qty, fill.last_px, fill.position_id))
            .collect::<Vec<_>>(),
        vec![
            (
                Quantity::from("3.000"),
                Price::from("1499.00"),
                Some(source_id)
            ),
            (
                Quantity::from("1.000"),
                Price::from("1498.00"),
                Some(source_id)
            ),
            (
                Quantity::from("1.000"),
                Price::from("1497.00"),
                Some(source_id)
            ),
        ]
    );
    assert_eq!(
        fills.iter().map(|fill| fill.account_id).collect::<Vec<_>>(),
        vec![account_id; 3]
    );
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), Quantity::from("5.000"));
    assert_eq!(source.side, PositionSide::Flat);
    assert_eq!(source.quantity, Quantity::from("0.000"));
    assert_eq!(destination.side, PositionSide::Short);
    assert_eq!(destination.quantity, Quantity::from("3.000"));
    assert_eq!(
        destination.trade_ids,
        fills
            .iter()
            .map(|fill| fill.trade_id)
            .collect::<AHashSet<_>>()
    );
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 2);
}

#[rstest]
fn test_fixed_fee_model_charges_once_across_multiple_book_levels(
    instrument_eth_usdt: InstrumentAny,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    account_id: AccountId,
) {
    let fee_model =
        FeeModelAny::Fixed(FixedFeeModel::new(Money::new(1.0, Currency::USD()), None).unwrap());
    let cache = Rc::new(RefCell::new(Cache::default()));

    let engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        FillModelHandle::default(),
        fee_model.into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Cash,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );
    let mut engine = CachingEngine { engine, cache };

    for (price, order_id) in [("1500.00", 1_u64), ("1501.00", 2_u64)] {
        let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Sell,
                Price::from(price),
                Quantity::from("0.500"),
                order_id,
            ))
            .build();
        engine.process_order_book_delta(&delta).unwrap();
    }

    // Market buy sweeps both ask levels in a single apply_fills pass
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);

    let fills: Vec<OrderFilled> = get_order_event_handler_messages(&order_event_handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(f) => Some(f),
            _ => None,
        })
        .collect();
    assert_eq!(fills.len(), 2);

    let usd = Currency::USD();
    let first_commission = fills[0].commission.expect("fill has commission");
    let second_commission = fills[1].commission.expect("fill has commission");
    assert_eq!(first_commission, Money::new(1.0, usd));
    assert_eq!(second_commission, Money::new(0.0, usd));
}

#[rstest]
fn test_oco_sibling_canceled_in_same_iteration_is_not_matched(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    engine_config: OrderMatchingEngineConfig,
    #[values(false, true)] defer_events: bool,
    #[values(OrderType::Limit, OrderType::StopMarket, OrderType::StopLimit)] order_type: OrderType,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let order_event_handler = order_event_handler_with_cache(cache.clone());
    let mut engine_l2 = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        Some(engine_config),
    );

    let bid = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("1499.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&bid).unwrap();

    let (price_a, price_b, bid_after) = if order_type == OrderType::Limit {
        ("1500.00", "1501.00", "1502.00")
    } else {
        ("1496.00", "1495.00", "1496.00")
    };
    let client_order_id_a = ClientOrderId::from("O-19700101-000000-001-001-1");
    let client_order_id_b = ClientOrderId::from("O-19700101-000000-001-001-2");
    let mut order_a = OrderTestBuilder::new(order_type)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::from("1498.00"))
        .price(Price::from(price_a))
        .quantity(Quantity::from("1.000"))
        .contingency_type(ContingencyType::Oco)
        .client_order_id(client_order_id_a)
        .linked_order_ids(vec![client_order_id_b])
        .submit(true)
        .build();
    let mut order_b = OrderTestBuilder::new(order_type)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::from("1497.00"))
        .price(Price::from(price_b))
        .quantity(Quantity::from("1.000"))
        .contingency_type(ContingencyType::Oco)
        .client_order_id(client_order_id_b)
        .linked_order_ids(vec![client_order_id_a])
        .submit(true)
        .build();

    {
        let mut cache_mut = cache.borrow_mut();
        cache_mut
            .add_order(order_a.clone(), None, None, false)
            .unwrap();
        cache_mut
            .add_order(order_b.clone(), None, None, false)
            .unwrap();
    }

    engine_l2.process_order(&mut order_a, account_id);
    engine_l2.process_order(&mut order_b, account_id);
    clear_order_event_handler_messages(&order_event_handler);

    let pending = Rc::new(RefCell::new(Vec::new()));
    if defer_events {
        let events = pending.clone();
        engine_l2.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
    }

    // Both legs match in one snapshot; the first fill cancels the queued sibling
    let bid_remove = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Delete)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from("1499.00"),
            Quantity::from("1.000"),
            1,
        ))
        .build();
    engine_l2.process_order_book_delta(&bid_remove).unwrap();
    let bid_drop = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Buy,
            Price::from(bid_after),
            Quantity::from("1.000"),
            2,
        ))
        .build();
    engine_l2.process_order_book_delta(&bid_drop).unwrap();

    let events = if defer_events {
        pending.borrow().clone()
    } else {
        get_order_event_handler_messages(&order_event_handler)
    };
    let count = |f: &dyn Fn(&OrderEventAny) -> bool| events.iter().filter(|e| f(e)).count();
    assert_eq!(
        count(&|e| matches!(e, OrderEventAny::Triggered(_))),
        usize::from(order_type == OrderType::StopLimit),
        "only the first stop-limit leg may emit OrderTriggered: {events:?}"
    );
    assert_eq!(
        count(&|e| matches!(e, OrderEventAny::Filled(_))),
        1,
        "exactly one leg may fill: {events:?}"
    );
    assert_eq!(
        count(&|e| matches!(e, OrderEventAny::Canceled(_))),
        1,
        "exactly one leg must be canceled: {events:?}"
    );
    assert_eq!(
        events.len(),
        2 + usize::from(order_type == OrderType::StopLimit)
    );

    for event in &events {
        match event {
            OrderEventAny::Filled(fill) => {
                assert_eq!(fill.client_order_id, client_order_id_a);
                assert_eq!(fill.last_qty, Quantity::from("1.000"));
            }
            OrderEventAny::Canceled(event) => assert_eq!(event.client_order_id, client_order_id_b),
            _ => {}
        }
    }
}

#[rstest]
fn test_deferred_marketable_modify_partial_fills(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] apply_update_before_refresh: bool,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let _handler = order_event_handler_with_cache(cache.clone());

    let engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::Fixed(FixedFeeModel::new(Money::from("1 USDT"), None).unwrap()).into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig {
            liquidity_consumption: true,
            ..Default::default()
        },
    );

    let mut engine = CachingEngine {
        engine,
        cache: cache.clone(),
    };

    let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("101.00"),
            Quantity::from("0.400"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&delta).unwrap();
    let id = ClientOrderId::from("O-DEFERRED-MARKETABLE");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("99.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(id)
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    let pending = Rc::new(RefCell::new(Vec::new()));
    let events = pending.clone();
    engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
    let command = ModifyOrder::new(
        order.trader_id(),
        None,
        order.strategy_id(),
        order.instrument_id(),
        id,
        None,
        Some(Quantity::from("0.700")),
        Some(Price::from("102.00")),
        None,
        UUID4::new(),
        UnixNanos::from(1),
        None,
        None,
    );
    engine.process_modify(&command, account_id);
    assert_eq!(pending.borrow().len(), 2);

    {
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.quantity(), Quantity::from("1.000"));
        assert_eq!(order.liquidity_side(), Some(LiquiditySide::NoLiquiditySide));
    }

    if apply_update_before_refresh {
        let event = pending.borrow()[0].clone();
        cache.borrow_mut().update_order(&event).unwrap();
    }
    let refreshed = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("102.00"),
            Quantity::from("1.000"),
            2,
        ))
        .build();
    engine.process_order_book_delta(&refreshed).unwrap();
    engine.iterate(UnixNanos::from(2), AggressorSide::NoAggressor);
    let events = pending.borrow().clone();
    assert_eq!(events.len(), 3);
    let OrderEventAny::Updated(update) = &events[0] else {
        panic!("Expected update");
    };
    assert_eq!(update.quantity, Quantity::from("0.700"));
    assert_eq!(update.price, Some(Price::from("102.00")));
    for (event, price, quantity, commission) in [
        (&events[1], "101.00", "0.400", "1 USDT"),
        (&events[2], "102.00", "0.300", "0 USDT"),
    ] {
        let OrderEventAny::Filled(fill) = event else {
            panic!("Expected fill");
        };
        assert_eq!(fill.client_order_id, id);
        assert_eq!(fill.last_px, Price::from(price));
        assert_eq!(fill.last_qty, Quantity::from(quantity));
        assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
        assert_eq!(fill.commission, Some(Money::from(commission)));
    }
    assert!(!engine.order_exists(id));

    for event in events.iter().skip(usize::from(apply_update_before_refresh)) {
        cache.borrow_mut().update_order(event).unwrap();
    }
    let cache = cache.borrow();
    let order = cache.order(&id).unwrap();
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.quantity(), Quantity::from("0.700"));
    assert_eq!(order.filled_qty(), Quantity::from("0.700"));
    assert_eq!(order.leaves_qty(), Quantity::from("0.000"));
    assert_eq!(order.price(), Some(Price::from("102.00")));
    assert_eq!(
        order.commissions().get(&Currency::USDT()),
        Some(&Money::from("1 USDT"))
    );
}

#[rstest]
fn test_deferred_stop_limit_modify_preserves_prices_when_triggered(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(cache.clone());

    let engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::default(),
    );

    let mut engine = CachingEngine {
        engine,
        cache: cache.clone(),
    };

    let quote = |ask: &str, ts| {
        QuoteTick::new(
            instrument_eth_usdt.id(),
            Price::from("99.00"),
            Price::from(ask),
            Quantity::from("2.000"),
            Quantity::from("2.000"),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };
    engine.process_quote_tick(&quote("100.00", 1));
    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .client_order_id(ClientOrderId::from("PENDING-STOP-LIMIT"))
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::from("105.00"))
        .price(Price::from("106.00"))
        .post_only(true)
        .submit(true)
        .build();
    let id = order.client_order_id();
    engine.process_order(&mut order, account_id);
    let pending = Rc::new(RefCell::new(Vec::new()));
    let events = pending.clone();
    engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
    engine.process_modify(
        &ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            id,
            None,
            None,
            Some(Price::from("102.00")),
            Some(Price::from("103.00")),
            UUID4::new(),
            UnixNanos::from(2),
            None,
            None,
        ),
        account_id,
    );
    engine.process_quote_tick(&quote("103.00", 3));
    let events = pending.borrow();
    assert_eq!(events.len(), 2);
    assert!(matches!(&events[0], OrderEventAny::Updated(update) if update.client_order_id == id));
    assert!(
        matches!(&events[1], OrderEventAny::Triggered(triggered) if triggered.client_order_id == id)
    );
    assert!(engine.order_exists(id));
    cache.borrow_mut().update_order(&events[0]).unwrap();
    drop(events);
    engine.set_event_handler(Rc::new(|event| {
        msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), event);
    }));
    clear_order_event_handler_messages(&handler);
    engine.process_quote_tick(&quote("102.00", 4));
    let events = get_order_event_handler_messages(&handler);
    assert_eq!(events.len(), 1);
    let OrderEventAny::Filled(fill) = &events[0] else {
        panic!("Expected fill, was {:?}", events[0]);
    };
    assert_eq!(fill.client_order_id, id);
    assert_eq!(fill.last_px, Price::from("102.00"));
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
    assert_eq!(fill.liquidity_side, LiquiditySide::Maker);
    assert_eq!(
        cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Filled
    );
}

#[rstest]
fn test_deferred_oto_children_wait_for_parent_fills(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] oto_full_trigger: bool,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        Some(OrderMatchingEngineConfig {
            oto_full_trigger,
            liquidity_consumption: true,
            ..Default::default()
        }),
    );
    let pending = Rc::new(RefCell::new(Vec::new()));
    let events = pending.clone();
    engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
    let parent_id = ClientOrderId::from("O-DEFERRED-OTO-PARENT");
    let child_id = ClientOrderId::from("O-DEFERRED-OTO-CHILD");
    let mut parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .price(Price::from("1400.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(parent_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let mut child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .price(Price::from("1600.00"))
        .quantity(Quantity::from("1.000"))
        .client_order_id(child_id)
        .parent_order_id(parent_id)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child.clone(), None, None, false)
        .unwrap();

    // Submit-list processing runs every child before deferred acceptance is applied
    engine.process_order(&mut parent, account_id);
    engine.process_order(&mut child, account_id);
    assert!(engine.order_exists(parent_id));
    assert!(!engine.order_exists(child_id));
    assert_eq!(pending.borrow().len(), 1);
    for event in pending.borrow_mut().drain(..) {
        cache.borrow_mut().update_order(&event).unwrap();
    }

    for (index, price, quantity) in [(1, "1400.00", "0.400"), (2, "1399.00", "0.600")] {
        let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                OrderSide::Sell,
                Price::from(price),
                Quantity::from(quantity),
                index,
            ))
            .build();
        engine.process_order_book_delta(&delta).unwrap();
        assert_eq!(
            engine.order_exists(child_id),
            !oto_full_trigger || index == 2
        );
    }

    let events = pending.borrow();
    let fills: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((fill.client_order_id, fill.last_qty)),
            _ => None,
        })
        .collect();
    let accepted: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Accepted(event) => Some(event.client_order_id),
            _ => None,
        })
        .collect();
    assert_eq!(
        fills,
        vec![
            (parent_id, Quantity::from("0.400")),
            (parent_id, Quantity::from("0.600"))
        ]
    );
    assert_eq!(accepted, vec![child_id]);
    assert_eq!(events.len(), 3);
    assert!(!engine.order_exists(parent_id));
}

// A margin engine whose events queue until the test drains them, as the sandbox sends them
// through the live execution channel
fn deferred_margin_engine(
    instrument: &InstrumentAny,
    oms_type: OmsType,
    cache: &Rc<RefCell<Cache>>,
    pending: &Rc<RefCell<Vec<OrderEventAny>>>,
) -> OrderMatchingEngine {
    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        oms_type,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        engine_config(),
    );
    let events = pending.clone();
    engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
    engine.process_quote_tick(&QuoteTick::new(
        instrument.id(),
        Price::from("1499.00"),
        Price::from("1501.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    ));
    engine
}

fn event_types_for(
    events: &[OrderEventAny],
    client_order_id: ClientOrderId,
) -> Vec<OrderEventType> {
    events
        .iter()
        .filter(|event| event.client_order_id() == client_order_id)
        .map(|event| event.event_type())
        .collect()
}

// A submit-order-list validates every leg before the cache applies the entry fill, so the
// reduce-only exits must count the fill the engine has emitted
#[rstest]
fn test_deferred_bracket_reduce_only_exits_count_unapplied_entry_fill(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(OmsType::Netting, OmsType::Hedging)] oms_type: OmsType,
    #[values(OrderSide::Buy, OrderSide::Sell)] entry_side: OrderSide,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let pending = Rc::new(RefCell::new(Vec::new()));
    let mut engine = deferred_margin_engine(&instrument_eth_usdt, oms_type, &cache, &pending);
    let (exit_side, sl_trigger, tp_price) = match entry_side {
        OrderSide::Buy => (OrderSide::Sell, "1400.00", "1600.00"),
        _ => (OrderSide::Buy, "1600.00", "1400.00"),
    };
    let entry_id = ClientOrderId::from("O-DEFERRED-BRACKET-ENTRY");
    let sl_id = ClientOrderId::from("O-DEFERRED-BRACKET-SL");
    let tp_id = ClientOrderId::from("O-DEFERRED-BRACKET-TP");
    let entry = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(entry_side)
        .quantity(Quantity::from("1.000"))
        .client_order_id(entry_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![sl_id, tp_id])
        .submit(true)
        .build();
    let sl = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(exit_side)
        .trigger_price(Price::from(sl_trigger))
        .quantity(Quantity::from("1.000"))
        .reduce_only(true)
        .client_order_id(sl_id)
        .parent_order_id(entry_id)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![tp_id])
        .submit(true)
        .build();
    let tp = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(exit_side)
        .price(Price::from(tp_price))
        .quantity(Quantity::from("1.000"))
        .reduce_only(true)
        .client_order_id(tp_id)
        .parent_order_id(entry_id)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![sl_id])
        .submit(true)
        .build();
    let mut orders = [entry, sl, tp];

    for order in &orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    for order in &mut orders {
        engine.process_order(order, account_id);
    }

    let events = pending.borrow();
    assert_eq!(
        event_types_for(&events, entry_id),
        vec![OrderEventType::Filled]
    );
    assert_eq!(
        event_types_for(&events, sl_id),
        vec![OrderEventType::Accepted]
    );
    assert_eq!(
        event_types_for(&events, tp_id),
        vec![OrderEventType::Accepted]
    );
}

#[rstest]
#[case::reduces(OrderSide::Sell, OrderEventType::Accepted)]
#[case::increases(OrderSide::Buy, OrderEventType::Rejected)]
fn test_deferred_reduce_only_order_checks_side_of_unapplied_fill(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] side: OrderSide,
    #[case] expected: OrderEventType,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let pending = Rc::new(RefCell::new(Vec::new()));
    let mut engine =
        deferred_margin_engine(&instrument_eth_usdt, OmsType::Netting, &cache, &pending);
    let price = match side {
        OrderSide::Buy => "1400.00",
        _ => "1600.00",
    };
    let entry = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-DEFERRED-OPEN"))
        .submit(true)
        .build();
    let reduce_only = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .price(Price::from(price))
        .quantity(Quantity::from("1.000"))
        .reduce_only(true)
        .client_order_id(ClientOrderId::from("O-DEFERRED-REDUCE-ONLY"))
        .submit(true)
        .build();
    let mut orders = [entry, reduce_only];

    for order in &mut orders {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        engine.process_order(order, account_id);
    }

    assert_eq!(
        event_types_for(&pending.borrow(), orders[1].client_order_id()),
        vec![expected]
    );
}

// Fills the cache has applied must not count again, or a position closed by a deferred fill
// would read as open in that fill's direction
#[rstest]
fn test_reduce_only_order_after_deferred_close_is_rejected(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_position(cache.clone(), instrument_eth_usdt.clone());
    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        Some(AccountType::Margin),
        Some(engine_config()),
    );
    engine.process_quote_tick(&QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1499.00"),
        Price::from("1501.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    ));
    let market = |client_order_id: &str, side: OrderSide| {
        OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_eth_usdt.id())
            .side(side)
            .quantity(Quantity::from("1.000"))
            .client_order_id(ClientOrderId::from(client_order_id))
            .submit(true)
            .build()
    };

    for (client_order_id, side) in [("O-OPEN", OrderSide::Buy), ("O-CLOSE", OrderSide::Sell)] {
        run_with_dispatch(&mut engine, true, |engine| {
            engine.process_order(&mut market(client_order_id, side), account_id);
        });
    }
    let position_id = PositionId::new(format!(
        "{}-{}",
        instrument_eth_usdt.id(),
        StrategyId::test_default()
    ));
    assert!(cache.borrow().position(&position_id).unwrap().is_closed());

    let reduce_only_id = ClientOrderId::from("O-REDUCE-ONLY");
    run_with_dispatch(&mut engine, true, |engine| {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_eth_usdt.id())
            .side(OrderSide::Buy)
            .price(Price::from("1400.00"))
            .quantity(Quantity::from("1.000"))
            .reduce_only(true)
            .client_order_id(reduce_only_id)
            .submit(true)
            .build();
        engine.process_order(&mut order, account_id);
    });

    assert_eq!(
        event_types_for(&get_order_event_handler_messages(&handler), reduce_only_id),
        vec![OrderEventType::Rejected]
    );
}

#[allow(
    clippy::too_many_arguments,
    reason = "rstest strips function attributes; cases vary exit policy, identity, quantity, and acknowledgement"
)]
mod cash_binary_option_inventory {
    use super::*;

    #[rstest]
    #[case::ordinary_without_reduce_only(false, false)]
    #[case::ordinary_with_reduce_only(true, false)]
    #[case::reduce_only(true, true)]
    fn test_deferred_binary_option_oto_exit(
        account_id: AccountId,
        #[case] use_reduce_only: bool,
        #[case] reduce_only: bool,
        #[values(OmsType::Netting, OmsType::Hedging)] oms_type: OmsType,
        #[values(OrderType::Market, OrderType::Limit)] order_type: OrderType,
        #[values("4.00", "5.00", "6.00")] quantity: &str,
        #[values(0, 1, 2)] acknowledged_fills: usize,
        #[values(false, true)] use_position_ids: bool,
    ) {
        let instrument = InstrumentAny::BinaryOption(binary_option());
        let cache = Rc::new(RefCell::new(Cache::default()));

        let mut engine = OrderMatchingEngine::new(
            instrument.clone(),
            1,
            FillModelHandle::default(),
            FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
            BookType::L1_MBP,
            oms_type,
            AccountType::Cash,
            Rc::new(RefCell::new(VirtualClock::new())),
            cache.clone(),
            OrderMatchingEngineConfig {
                use_reduce_only,
                use_position_ids,
                oto_full_trigger: true,
                ..Default::default()
            },
        );

        let pending = Rc::new(RefCell::new(Vec::new()));
        let events = pending.clone();
        engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
        engine.process_quote_tick(&QuoteTick::new(
            instrument.id(),
            Price::from("0.490"),
            Price::from("0.510"),
            Quantity::from("100.00"),
            Quantity::from("100.00"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ));
        let parent_id = ClientOrderId::from("OPT-OTO-ENTRY");
        let child_id = ClientOrderId::from("OPT-OTO-EXIT");
        let mut parent = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("5.00"))
            .client_order_id(parent_id)
            .contingency_type(ContingencyType::Oto)
            .linked_order_ids(vec![child_id])
            .build();
        parent
            .apply(TestOrderEventStubs::submitted(&parent, account_id))
            .unwrap();
        let mut child_builder = OrderTestBuilder::new(order_type);
        child_builder
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from(quantity))
            .client_order_id(child_id)
            .parent_order_id(parent_id)
            .reduce_only(reduce_only);

        if order_type == OrderType::Limit {
            child_builder.price(Price::from("0.490"));
        }

        let mut child = child_builder.build();
        child
            .apply(TestOrderEventStubs::submitted(&child, account_id))
            .unwrap();

        for order in [&parent, &child] {
            cache
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
        }

        engine.process_order(&mut parent, account_id);

        let events = pending.borrow().clone();

        let fill_events: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill.clone()),
                _ => None,
            })
            .collect();

        let child_events: Vec<_> = events
            .iter()
            .filter(|event| event.client_order_id() == child_id)
            .map(|event| event.event_type())
            .collect();
        let oversized = quantity == "6.00";
        assert_eq!(
            cache
                .borrow()
                .positions_total_count(None, None, None, None, None),
            0
        );
        assert_eq!(
            fill_events
                .iter()
                .map(|fill| (fill.client_order_id, fill.last_qty))
                .collect::<Vec<_>>(),
            if oversized {
                vec![(parent_id, Quantity::from("5.00"))]
            } else {
                vec![
                    (parent_id, Quantity::from("5.00")),
                    (child_id, Quantity::from(quantity)),
                ]
            }
        );
        assert_eq!(
            child_events,
            match (oversized, order_type) {
                (true, _) => vec![OrderEventType::Rejected],
                (false, OrderType::Limit) => {
                    vec![OrderEventType::Accepted, OrderEventType::Filled]
                }
                (false, _) => vec![OrderEventType::Filled],
            }
        );

        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        cache
            .borrow_mut()
            .add_account(CashAccount::default().into())
            .unwrap();

        let mut execution = ExecutionEngine::new(
            Rc::new(RefCell::new(VirtualClock::new())),
            cache.clone(),
            None,
        );
        execution.register_oms_type(parent.strategy_id(), oms_type);
        let mut applied_fills = 0;

        for event in &events {
            if applied_fills == acknowledged_fills {
                break;
            }

            execution.process(event);

            if matches!(event, OrderEventAny::Filled(_)) {
                applied_fills += 1;
            }
        }

        let position_id = cache
            .borrow()
            .position_id(&parent_id)
            .copied()
            .unwrap_or_else(|| {
                PositionId::new(format!("{}-{}", instrument.id(), parent.strategy_id()))
            });

        if applied_fills > 0 {
            assert_eq!(
                cache.borrow().position(&position_id).unwrap().quantity,
                if applied_fills == 1 {
                    Quantity::from("5.00")
                } else {
                    Quantity::from("5.00") - Quantity::from(quantity)
                }
            );
        }

        pending.borrow_mut().clear();

        let remaining = if oversized {
            Quantity::from("5.00")
        } else {
            Quantity::from("5.00") - Quantity::from(quantity)
        };

        let mut oversell = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(remaining + Quantity::from("1.00"))
            .client_order_id(ClientOrderId::from("OPT-OTO-OVERSELL"))
            .build();
        oversell
            .apply(TestOrderEventStubs::submitted(&oversell, account_id))
            .unwrap();
        cache
            .borrow_mut()
            .add_order(oversell.clone(), Some(position_id), None, false)
            .unwrap();

        engine.process_order(&mut oversell, account_id);

        let events = pending.borrow();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].client_order_id(), oversell.client_order_id());
        assert_eq!(events[0].event_type(), OrderEventType::Rejected);
    }

    #[rstest]
    fn test_binary_option_oto_exit_after_partial_entry(
        account_id: AccountId,
        #[values(false, true)] oto_full_trigger: bool,
        #[values(OmsType::Netting, OmsType::Hedging)] oms_type: OmsType,
    ) {
        let instrument = InstrumentAny::BinaryOption(binary_option());
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        cache
            .borrow_mut()
            .add_account(CashAccount::default().into())
            .unwrap();

        let mut engine = OrderMatchingEngine::new(
            instrument.clone(),
            1,
            FillModelHandle::default(),
            FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
            BookType::L2_MBP,
            oms_type,
            AccountType::Cash,
            Rc::new(RefCell::new(VirtualClock::new())),
            cache.clone(),
            OrderMatchingEngineConfig {
                oto_full_trigger,
                ..Default::default()
            },
        );

        let pending = Rc::new(RefCell::new(Vec::new()));
        let events = pending.clone();
        engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
        engine
            .process_order_book_delta(
                &OrderBookDeltaTestBuilder::new(instrument.id())
                    .book_action(BookAction::Add)
                    .book_order(BookOrder::new(
                        OrderSide::Buy,
                        Price::from("0.490"),
                        Quantity::from("100.00"),
                        1,
                    ))
                    .build(),
            )
            .unwrap();
        let parent_id = ClientOrderId::from("OPT-PARTIAL-ENTRY");
        let child_id = ClientOrderId::from("OPT-PARTIAL-EXIT");
        let mut parent = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .price(Price::from("0.520"))
            .quantity(Quantity::from("5.00"))
            .client_order_id(parent_id)
            .contingency_type(ContingencyType::Oto)
            .linked_order_ids(vec![child_id])
            .build();
        parent
            .apply(TestOrderEventStubs::submitted(&parent, account_id))
            .unwrap();
        let mut child = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .price(Price::from("0.490"))
            .quantity(Quantity::from("5.00"))
            .client_order_id(child_id)
            .parent_order_id(parent_id)
            .build();
        child
            .apply(TestOrderEventStubs::submitted(&child, account_id))
            .unwrap();

        for order in [&parent, &child] {
            cache
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
        }

        let mut execution = ExecutionEngine::new(
            Rc::new(RefCell::new(VirtualClock::new())),
            cache.clone(),
            None,
        );
        execution.register_oms_type(parent.strategy_id(), oms_type);
        engine.process_order(&mut parent, account_id);
        engine.process_order(&mut child, account_id);

        for event in pending.borrow_mut().drain(..) {
            execution.process(&event);
        }

        let mut outcomes = Vec::new();

        for (order_id, price, quantity) in [(2, "0.510", "2.00"), (3, "0.500", "3.00")] {
            engine
                .process_order_book_delta(
                    &OrderBookDeltaTestBuilder::new(instrument.id())
                        .book_action(BookAction::Add)
                        .book_order(BookOrder::new(
                            OrderSide::Sell,
                            Price::from(price),
                            Quantity::from(quantity),
                            order_id,
                        ))
                        .build(),
                )
                .unwrap();

            for event in pending.borrow_mut().drain(..) {
                execution.process(&event);
                outcomes.push(event);
            }
        }

        let fills = outcomes
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => {
                    Some((fill.client_order_id, fill.order_side, fill.last_qty))
                }
                _ => None,
            })
            .collect::<Vec<_>>();

        let mut expected_fills = vec![
            (parent_id, OrderSide::Buy, Quantity::from("2.00")),
            (parent_id, OrderSide::Buy, Quantity::from("3.00")),
        ];

        if oto_full_trigger {
            expected_fills.push((child_id, OrderSide::Sell, Quantity::from("5.00")));
        }

        let cache = cache.borrow();
        let position = cache.position_for_order(&parent_id).unwrap();
        assert_eq!(fills, expected_fills);
        assert_eq!(
            cache.order(&parent_id).unwrap().status(),
            OrderStatus::Filled
        );
        assert_eq!(
            cache.order(&child_id).unwrap().status(),
            if oto_full_trigger {
                OrderStatus::Filled
            } else {
                OrderStatus::Rejected
            }
        );
        assert_eq!(
            position.quantity,
            Quantity::from(if oto_full_trigger { "0.00" } else { "5.00" })
        );
        assert_eq!(
            position.side,
            if oto_full_trigger {
                PositionSide::Flat
            } else {
                PositionSide::Long
            }
        );
        assert_eq!(cache.positions_total_count(None, None, None, None, None), 1);
    }

    #[rstest]
    #[case::hedging_virtual(OmsType::Hedging, Some("P-OPT-SELECTED"), true, false)]
    #[case::hedging_flipped(OmsType::Hedging, Some("P-OPT-SELECTED"), true, true)]
    #[case::hedging_venue(OmsType::Hedging, Some("SIM-OPT-SELECTED"), false, false)]
    #[case::netting(OmsType::Netting, None, false, false)]
    fn test_binary_option_pending_short_cover_preserves_position_identity(
        account_id: AccountId,
        #[case] oms_type: OmsType,
        #[case] position_id: Option<&str>,
        #[case] rejects_flipped_exit: bool,
        #[case] selects_flipped_position: bool,
        #[values("10.00", "6.00", "5.00", "4.00")] first_quantity: &str,
        #[values(0, 1, 2)] acknowledged_fills: usize,
        #[values("4.00", "5.00", "6.00")] exit_quantity: &str,
    ) {
        let instrument = InstrumentAny::BinaryOption(binary_option());
        let cover_quantity = Quantity::from("10.00");
        let first_quantity = Quantity::from(first_quantity);
        let chunked = first_quantity < cover_quantity;
        let exit_quantity = Quantity::from(exit_quantity);
        let rejects_flipped_exit = rejects_flipped_exit && first_quantity != Quantity::from("5.00");

        let position_id = position_id.map_or_else(
            || {
                PositionId::new(format!(
                    "{}-{}",
                    instrument.id(),
                    StrategyId::test_default()
                ))
            },
            PositionId::from,
        );

        let cache = Rc::new(RefCell::new(Cache::default()));

        let mut engine = OrderMatchingEngine::new(
            instrument.clone(),
            1,
            FillModelHandle::default(),
            FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
            BookType::L2_MBP,
            oms_type,
            AccountType::Cash,
            Rc::new(RefCell::new(VirtualClock::new())),
            cache.clone(),
            OrderMatchingEngineConfig::default(),
        );
        let pending = Rc::new(RefCell::new(Vec::new()));
        let events = pending.clone();
        engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));

        for (order_id, side, price, quantity) in [
            (1, OrderSide::Buy, "0.490", Quantity::from("100.00")),
            (2, OrderSide::Sell, "0.510", first_quantity),
            (3, OrderSide::Sell, "0.520", cover_quantity),
        ] {
            engine
                .process_order_book_delta(
                    &OrderBookDeltaTestBuilder::new(instrument.id())
                        .book_action(BookAction::Add)
                        .book_order(BookOrder::new(side, Price::from(price), quantity, order_id))
                        .build(),
                )
                .unwrap();
        }

        let opening = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from("5.00"))
            .client_order_id(ClientOrderId::from("OPT-SHORT-OPEN"))
            .build();
        let opening_fill = build_order_filled(
            opening.trader_id(),
            opening.strategy_id(),
            instrument.id(),
            opening.client_order_id(),
            VenueOrderId::from("V-OPT-SHORT-OPEN"),
            account_id,
            TradeId::from("T-OPT-SHORT-OPEN"),
            OrderSide::Sell,
            OrderType::Market,
            opening.quantity(),
            Price::from("0.490"),
            instrument.quote_currency(),
            LiquiditySide::Taker,
            Some(position_id),
            Some(Money::zero(instrument.quote_currency())),
        );
        cache
            .borrow_mut()
            .add_position(&Position::new(&instrument, opening_fill), oms_type)
            .unwrap();
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        cache
            .borrow_mut()
            .add_account(CashAccount::default().into())
            .unwrap();

        let mut execution = ExecutionEngine::new(
            Rc::new(RefCell::new(VirtualClock::new())),
            cache.clone(),
            None,
        );
        execution.register_oms_type(opening.strategy_id(), oms_type);

        let mut submit = |client_order_id, side, quantity, position_id| {
            let mut order = OrderTestBuilder::new(OrderType::Market)
                .instrument_id(instrument.id())
                .side(side)
                .quantity(quantity)
                .client_order_id(ClientOrderId::from(client_order_id))
                .build();
            order
                .apply(TestOrderEventStubs::submitted(&order, account_id))
                .unwrap();
            cache
                .borrow_mut()
                .add_order(order.clone(), Some(position_id), None, false)
                .unwrap();
            engine.process_order(&mut order, account_id);
        };

        submit(
            "OPT-SHORT-COVER",
            OrderSide::Buy,
            cover_quantity,
            position_id,
        );
        let applied_events = acknowledged_fills.min(pending.borrow().len());
        for event in pending.borrow().iter().take(applied_events) {
            execution.process(event);
        }

        let exit_position_id = if selects_flipped_position {
            cache
                .borrow()
                .position_id(&ClientOrderId::from("OPT-SHORT-COVER"))
                .copied()
                .unwrap_or(position_id)
        } else {
            position_id
        };

        let rejects_exit = exit_quantity > Quantity::from("5.00")
            || (rejects_flipped_exit && exit_position_id == position_id);

        let remaining = Quantity::from("5.00")
            - if rejects_exit {
                Quantity::from("0.00")
            } else {
                exit_quantity
            };

        submit(
            "OPT-SHORT-EXIT",
            OrderSide::Sell,
            exit_quantity,
            exit_position_id,
        );

        let events = pending.borrow();
        assert_eq!(events.len(), 2 + usize::from(chunked));

        let OrderEventAny::Filled(cover) = &events[0] else {
            panic!("Expected short cover fill");
        };

        assert_eq!(
            cover.client_order_id,
            ClientOrderId::from("OPT-SHORT-COVER")
        );
        assert_eq!(cover.last_qty, first_quantity);
        assert_eq!(cover.order_side, OrderSide::Buy);
        assert_eq!(cover.last_px, Price::from("0.510"));
        assert_eq!(cover.position_id, None);
        assert_eq!(cover.instrument_id, instrument.id());
        assert_eq!(cover.account_id, account_id);

        if chunked {
            let OrderEventAny::Filled(remainder) = &events[1] else {
                panic!("Expected short cover remainder fill");
            };

            assert_eq!(remainder.client_order_id, cover.client_order_id);
            assert_eq!(remainder.last_qty, cover_quantity - first_quantity);
            assert_eq!(remainder.last_px, Price::from("0.520"));
            assert_eq!(remainder.position_id, None);
        }

        assert_eq!(
            events.last().unwrap().client_order_id(),
            ClientOrderId::from("OPT-SHORT-EXIT")
        );
        assert_eq!(
            events.last().unwrap().event_type(),
            if rejects_exit {
                OrderEventType::Rejected
            } else {
                OrderEventType::Filled
            }
        );

        for event in events.iter().skip(applied_events) {
            execution.process(event);
        }

        assert_eq!(
            cache.borrow().position(&position_id).unwrap().quantity,
            if rejects_flipped_exit {
                Quantity::from("0.00")
            } else {
                remaining
            }
        );

        if rejects_flipped_exit {
            let cache = cache.borrow();
            let positions = cache.positions_open(None, Some(&instrument.id()), None, None, None);
            assert_eq!(positions.len(), usize::from(remaining.non_zero()));
            let flipped_position_id = cache
                .position_id(&ClientOrderId::from("OPT-SHORT-COVER"))
                .unwrap();
            assert_ne!(*flipped_position_id, position_id);
            assert!(flipped_position_id.is_virtual());
            let flipped_position = cache.position(flipped_position_id).unwrap();
            assert_eq!(flipped_position.quantity, remaining);
            assert_eq!(flipped_position.is_long(), remaining.non_zero());
        }
    }
}

#[rstest]
fn test_deferred_market_to_limit_remainder_keeps_fill_price(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] acknowledge_initial_fill: bool,
    #[values(false, true)] modify_remainder: bool,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument_eth_usdt.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::new(dec!(0.0002), dec!(0.0004))).into(),
        BookType::L2_MBP,
        OmsType::Netting,
        AccountType::Cash,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig {
            liquidity_consumption: true,
            ..Default::default()
        },
    );

    let pending = Rc::new(RefCell::new(Vec::new()));
    let events = pending.clone();
    engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
    let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("0.400"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&delta).unwrap();
    let id = ClientOrderId::from("O-DEFERRED-MTL");
    let mut order = OrderTestBuilder::new(OrderType::MarketToLimit)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(id)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    engine.process_order(&mut order, account_id);

    assert_eq!(
        engine.get_core().get_order(id).unwrap().limit_price,
        Some(Price::from("1500.00"))
    );
    let initial_events: Vec<_> = pending.borrow_mut().drain(..).collect();
    assert_eq!(initial_events.len(), 3);

    if acknowledge_initial_fill {
        for event in &initial_events {
            cache.borrow_mut().update_order(event).unwrap();
        }
    }

    let remainder_price = Price::from(if modify_remainder {
        "1501.00"
    } else {
        "1500.00"
    });

    let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Update)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            remainder_price,
            Quantity::from("0.600"),
            1,
        ))
        .build();
    engine.process_order_book_delta(&delta).unwrap();

    if modify_remainder {
        let command = ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            id,
            None,
            None,
            Some(remainder_price),
            None,
            UUID4::new(),
            UnixNanos::from(1),
            None,
            None,
        );
        engine.process_modify(&command, account_id);
    }

    let events = pending.borrow();
    assert_eq!(events.len(), 1 + usize::from(modify_remainder));

    let OrderEventAny::Filled(fill) = &events[usize::from(modify_remainder)] else {
        panic!("Expected remainder fill");
    };

    assert_eq!(fill.client_order_id, id);
    assert_eq!(fill.last_qty, Quantity::from("0.600"));
    assert_eq!(fill.last_px, remainder_price);
    let cache = cache.borrow();
    let order = cache.order(&id).unwrap();
    let replayed = OrderAny::from_events(order.events_ref().to_vec()).unwrap();

    let expected_side = if acknowledge_initial_fill {
        LiquiditySide::Taker
    } else {
        LiquiditySide::NoLiquiditySide
    };

    assert_eq!(order.liquidity_side(), Some(expected_side));
    assert_eq!(order.liquidity_side(), replayed.liquidity_side());
    assert_eq!(
        fill.liquidity_side,
        if modify_remainder {
            LiquiditySide::Taker
        } else {
            LiquiditySide::Maker
        }
    );
    assert_eq!(
        fill.commission,
        Some(Money::from(if modify_remainder {
            "0.36024000 USDT"
        } else {
            "0.18000000 USDT"
        }))
    );
    assert!(!engine.order_exists(id));
}

#[rstest]
#[case(OrderType::Market, OrderSide::Buy, "25.00", "4.000")]
#[case(OrderType::Market, OrderSide::Sell, "20.00", "5.000")]
#[case(OrderType::Limit, OrderSide::Buy, "25.00", "4.000")]
#[case(OrderType::Limit, OrderSide::Sell, "20.00", "5.000")]
fn test_quote_quantity_converts_once_before_matching(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] order_type: OrderType,
    #[case] side: OrderSide,
    #[case] price: &str,
    #[case] quantity: &str,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    for (book_side, px, id) in [(OrderSide::Buy, "20.00", 1), (OrderSide::Sell, "25.00", 2)] {
        let delta = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
            .book_action(BookAction::Add)
            .book_order(BookOrder::new(
                book_side,
                Price::from(px),
                Quantity::from("200.000"),
                id,
            ))
            .build();
        engine.process_order_book_delta(&delta).unwrap();
    }

    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .quantity(Quantity::from("100.000"))
        .quote_quantity(true)
        .submit(true);

    if order_type == OrderType::Limit {
        builder.price(Price::from(price));
    }

    let mut order = builder.build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    engine.process_order(&mut order, account_id);
    engine.iterate(UnixNanos::from(1), AggressorSide::NoAggressor);

    match order_type {
        OrderType::Market => engine.fill_market_order(order.client_order_id()),
        OrderType::Limit => engine.fill_limit_order(order.client_order_id()),
        _ => unreachable!(),
    }

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        events.len(),
        2 + usize::from(order_type == OrderType::Limit)
    );

    let OrderEventAny::Updated(update) = &events[0] else {
        panic!("Expected conversion update")
    };

    assert_eq!(update.client_order_id, order.client_order_id());
    assert_eq!(update.quantity, Quantity::from(quantity));
    assert!(!update.is_quote_quantity);

    let OrderEventAny::Filled(fill) = events.last().unwrap() else {
        panic!("Expected fill")
    };

    assert_eq!(fill.client_order_id, order.client_order_id());
    assert_eq!(fill.order_side, side);
    assert_eq!(fill.last_px, Price::from(price));
    assert_eq!(fill.last_qty, Quantity::from(quantity));
    let cache = cache.borrow();
    let cached = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(cached.quantity(), Quantity::from(quantity));
    assert_eq!(cached.filled_qty(), Quantity::from(quantity));
    assert_eq!(cached.leaves_qty(), Quantity::from("0.000"));
    assert_eq!(cached.status(), OrderStatus::Filled);
    assert!(!cached.is_quote_quantity());
}

#[rstest]
#[case(OrderSide::Buy, "30.00", "3.000")]
#[case(OrderSide::Sell, "15.00", "6.000")]
fn test_quote_quantity_stop_converts_at_trigger_time(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] side: OrderSide,
    #[case] trigger: &str,
    #[case] quantity: &str,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );
    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("20.00"),
        Price::from("25.00"),
        Quantity::from("200.000"),
        Quantity::from("200.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    engine.process_quote_tick(&quote);
    let mut order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .quantity(Quantity::from("90.000"))
        .trigger_price(Price::from(trigger))
        .quote_quantity(true)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    engine.process_order(&mut order, account_id);
    let accepted = get_order_event_handler_messages(&handler);
    assert_eq!(accepted.len(), 1);
    assert!(
        matches!(&accepted[0], OrderEventAny::Accepted(event) if event.client_order_id == order.client_order_id())
    );
    assert_eq!(
        cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .quantity(),
        Quantity::from("90.000")
    );
    assert!(
        cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .is_quote_quantity()
    );
    clear_order_event_handler_messages(&handler);

    let quote = QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from(trigger),
        Price::from(trigger),
        Quantity::from("200.000"),
        Quantity::from("200.000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    engine.process_quote_tick(&quote);
    engine.process_quote_tick(&quote);

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(events.len(), 2);
    let OrderEventAny::Updated(update) = &events[0] else {
        panic!("Expected conversion update")
    };
    assert_eq!(update.quantity, Quantity::from(quantity));
    assert!(!update.is_quote_quantity);
    let OrderEventAny::Filled(fill) = &events[1] else {
        panic!("Expected stop fill")
    };
    assert_eq!(fill.client_order_id, order.client_order_id());
    assert_eq!(fill.order_side, side);
    assert_eq!(fill.last_qty, Quantity::from(quantity));
    assert_eq!(fill.last_px, Price::from(trigger));
    let cache = cache.borrow();
    let cached = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(cached.quantity(), Quantity::from(quantity));
    assert_eq!(cached.filled_qty(), Quantity::from(quantity));
    assert_eq!(cached.leaves_qty(), Quantity::from("0.000"));
    assert_eq!(cached.status(), OrderStatus::Filled);
    assert!(!cached.is_quote_quantity());
}

#[rstest]
#[case(OrderSide::Buy)]
#[case(OrderSide::Sell)]
fn test_quote_quantity_without_market_rejects(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] side: OrderSide,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .quantity(Quantity::from("100.000"))
        .quote_quantity(true)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    engine.process_order(&mut order, account_id);

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(events.len(), 1);
    let OrderEventAny::Rejected(rejected) = &events[0] else {
        panic!("Expected rejection")
    };
    assert_eq!(rejected.client_order_id, order.client_order_id());
    assert_eq!(
        rejected.reason.as_str(),
        "No market for ETHUSDT-PERP.BINANCE to convert quote quantity to base"
    );
    let cache = cache.borrow();
    let cached = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(cached.status(), OrderStatus::Rejected);
    assert_eq!(cached.quantity(), Quantity::from("100.000"));
    assert_eq!(cached.filled_qty(), Quantity::from("0.000"));
    assert!(cached.is_quote_quantity());
}

#[rstest]
#[case(
    OptionKind::Call,
    OrderSide::Buy,
    OrderSide::Sell,
    OrderSide::Buy,
    "160.00"
)]
#[case(
    OptionKind::Call,
    OrderSide::Sell,
    OrderSide::Buy,
    OrderSide::Sell,
    "160.00"
)]
#[case(
    OptionKind::Put,
    OrderSide::Buy,
    OrderSide::Sell,
    OrderSide::Sell,
    "140.00"
)]
#[case(
    OptionKind::Put,
    OrderSide::Sell,
    OrderSide::Buy,
    OrderSide::Buy,
    "140.00"
)]
fn test_option_physical_settlement_scales_quantity_and_side(
    account_id: AccountId,
    #[values(false, true)] futures: bool,
    #[case] kind: OptionKind,
    #[case] opening_side: OrderSide,
    #[case] closing_side: OrderSide,
    #[case] delivery_side: OrderSide,
    #[case] spot: &str,
) {
    let expiry = UnixNanos::from(2_000_000_000_000_000_000_u64);

    let (underlying, multiplier, delivery_quantity) = if futures {
        let mut underlying = futures_contract_es(Some(UnixNanos::default()), Some(expiry));
        underlying.multiplier = Quantity::from(50);
        (
            InstrumentAny::FuturesContract(underlying),
            Quantity::from(50),
            Quantity::from(2),
        )
    } else {
        (
            InstrumentAny::Equity(underlying_equity("OPRA")),
            Quantity::from(100),
            Quantity::from(200),
        )
    };

    let mut option = option_contract(
        underlying.id(),
        underlying.id().venue.as_str(),
        expiry,
        kind,
        SettlementType::Physical,
    );
    option.asset_class = underlying.asset_class();
    option.multiplier = multiplier;
    let option = InstrumentAny::OptionContract(option);
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_instrument(underlying.clone())
        .unwrap();
    cache
        .borrow_mut()
        .add_trade(TradeTick::new(
            underlying.id(),
            Price::from(spot),
            Quantity::from(10),
            AggressorSide::NoAggressor,
            TradeId::from("UNDERLYING"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();
    let opening = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(option.id())
        .side(opening_side)
        .quantity(Quantity::from(2))
        .client_order_id(ClientOrderId::from("OPEN-OPTION"))
        .submit(true)
        .build();
    let position_id = PositionId::from("OPTION-POSITION");
    let opening_fill = build_order_filled(
        opening.trader_id(),
        opening.strategy_id(),
        option.id(),
        opening.client_order_id(),
        VenueOrderId::from("OPEN-VENUE"),
        account_id,
        TradeId::from("OPEN-TRADE"),
        opening_side,
        OrderType::Market,
        Quantity::from(2),
        Price::from("5.00"),
        Currency::USD(),
        LiquiditySide::Taker,
        Some(position_id),
        Some(Money::zero(Currency::USD())),
    );
    let position = Position::new(&option, opening_fill.clone());
    cache
        .borrow_mut()
        .add_order(opening.clone(), Some(position_id), None, false)
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Filled(opening_fill))
        .unwrap();
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    let handler = order_event_handler_with_cache(cache.clone());
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(expiry);
    let mut engine = get_order_matching_engine(
        option.clone(),
        Some(clock),
        Some(cache.clone()),
        Some(AccountType::Margin),
        None,
    );

    engine.process_instrument_expiration(expiry);
    engine.process_instrument_expiration(expiry);

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(events.len(), 4);

    for (index, instrument_id, side, quantity, price, expected_position_id) in [
        (
            0,
            option.id(),
            closing_side,
            Quantity::from(2),
            Price::from("0.00"),
            Some(position_id),
        ),
        (
            1,
            underlying.id(),
            delivery_side,
            delivery_quantity,
            Price::from("149.00"),
            None,
        ),
    ] {
        let OrderEventAny::Accepted(accepted) = &events[index] else {
            panic!("Expected accepted settlement order")
        };
        let OrderEventAny::Filled(fill) = &events[index + 2] else {
            panic!("Expected settlement fill")
        };
        assert_eq!(fill.trader_id, opening.trader_id());
        assert_eq!(fill.strategy_id, opening.strategy_id());
        assert_eq!(fill.account_id, account_id);
        assert_eq!(fill.instrument_id, instrument_id);
        assert_eq!(fill.client_order_id, accepted.client_order_id);
        assert_eq!(fill.venue_order_id, accepted.venue_order_id);
        assert_eq!(fill.order_side, side);
        assert_eq!(fill.order_type, OrderType::Market);
        assert_eq!(fill.last_qty, quantity);
        assert_eq!(fill.last_px, price);
        assert_eq!(fill.position_id, expected_position_id);
        assert_eq!(fill.currency, Currency::USD());
        assert_eq!(fill.commission, Some(Money::zero(Currency::USD())));
        assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
        assert_eq!(fill.ts_event, expiry);
        assert_eq!(fill.ts_init, expiry);

        if index == 0 {
            let mut closed_position = position.clone();
            closed_position.apply(fill);

            let premium = if opening_side == OrderSide::Buy {
                dec!(-10)
            } else {
                dec!(10)
            } * multiplier.as_decimal();

            assert_eq!(
                closed_position.realized_pnl,
                Some(Money::from_decimal(premium, Currency::USD()).unwrap()),
            );
        } else {
            let mut delivery_fill = fill.clone();
            delivery_fill.position_id = Some(PositionId::from("UNDERLYING-POSITION"));
            let delivered_position = Position::new(&underlying, delivery_fill);

            let points = match (kind, opening_side) {
                (OptionKind::Call, OrderSide::Buy) => dec!(22),
                (OptionKind::Call, OrderSide::Sell) => dec!(-22),
                (OptionKind::Put, OrderSide::Buy) => dec!(18),
                (OptionKind::Put, OrderSide::Sell) => dec!(-18),
            };

            assert_eq!(
                delivered_position
                    .unrealized_pnl(Price::from(spot))
                    .unwrap(),
                Money::from_decimal(points * multiplier.as_decimal(), Currency::USD()).unwrap(),
            );
        }

        let cache = cache.borrow();
        let order = cache.order(&fill.client_order_id).unwrap();
        assert_eq!(order.order_side(), side);
        assert_eq!(order.quantity(), quantity);
        assert_eq!(order.filled_qty(), quantity);
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.is_reduce_only(), index == 0);
    }
    assert!(engine.is_expiration_processed());
}

#[rstest]
#[case::rounds_to_zero(Quantity::from(1))]
#[case::rounds_up(Quantity::from(3))]
fn test_option_physical_settlement_rejects_fractional_delivery(
    account_id: AccountId,
    #[case] quantity: Quantity,
) {
    let expiry = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let mut underlying = futures_contract_es(Some(UnixNanos::default()), Some(expiry));
    underlying.multiplier = Quantity::from(100);
    let underlying = InstrumentAny::FuturesContract(underlying);
    let mut option = option_contract(
        underlying.id(),
        underlying.id().venue.as_str(),
        expiry,
        OptionKind::Call,
        SettlementType::Physical,
    );
    option.multiplier = Quantity::from(50);
    let option = InstrumentAny::OptionContract(option);
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache.borrow_mut().add_instrument(option.clone()).unwrap();
    cache
        .borrow_mut()
        .add_instrument(underlying.clone())
        .unwrap();
    cache
        .borrow_mut()
        .add_trade(TradeTick::new(
            underlying.id(),
            Price::from("160.00"),
            Quantity::from(1),
            AggressorSide::NoAggressor,
            TradeId::from("UNDERLYING"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        ))
        .unwrap();
    let position =
        open_long_option_position(&cache, &option, account_id, quantity, Price::from("5.00"));
    let handler = order_event_handler_with_cache(cache.clone());
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(expiry);
    let mut engine = get_order_matching_engine(
        option,
        Some(clock),
        Some(cache.clone()),
        Some(AccountType::Margin),
        None,
    );

    engine.process_instrument_expiration(expiry);

    // A retry would settle against the corrected definition, so the failure must stay terminal
    let mut corrected = futures_contract_es(Some(UnixNanos::default()), Some(expiry));
    corrected.multiplier = Quantity::from(50);
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::FuturesContract(corrected))
        .unwrap();
    engine.process_instrument_expiration(expiry);

    let events = get_order_event_handler_messages(&handler);
    let cache = cache.borrow();
    let order_ids: Vec<ClientOrderId> = cache
        .orders(None, None, None, None, None)
        .into_iter()
        .map(|order| order.client_order_id())
        .collect();
    let open_positions: Vec<(PositionId, Quantity)> = cache
        .positions_open(None, None, None, None, None)
        .into_iter()
        .map(|position| (position.id, position.quantity))
        .collect();
    assert_eq!(events.len(), 1);

    let OrderEventAny::Canceled(canceled) = &events[0] else {
        panic!("Expected only the expiry cancel of the in-flight opening order")
    };

    assert_eq!(canceled.client_order_id, ClientOrderId::from("OPT-OPEN-1"));
    assert!(!engine.is_expiration_processed());
    assert_eq!(order_ids, vec![ClientOrderId::from("OPT-OPEN-1")]);
    assert_eq!(open_positions, vec![(position.id, quantity)]);
}

#[rstest]
#[case::clear(true)]
#[case::snapshot(false)]
fn test_l3_queue_batch_snapshot_clears_prior_depth(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] clear: bool,
) {
    let instrument_id = instrument_eth_usdt.id();
    let (mut engine, cache, handler) = get_l3_queue_position_engine(instrument_eth_usdt);
    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 1, "10.000", 1);
    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);
    let replacement = OrderBookDelta::new(
        instrument_id,
        if clear {
            BookAction::Add
        } else {
            BookAction::Update
        },
        BookOrder::new(
            OrderSide::Sell,
            Price::from("100.00"),
            Quantity::from("8.000"),
            1,
        ),
        RecordFlag::F_SNAPSHOT as u8,
        2,
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    let mut deltas = Vec::new();
    if clear {
        deltas.push(OrderBookDelta::clear(
            instrument_id,
            2,
            UnixNanos::from(2),
            UnixNanos::from(2),
        ));
    }
    deltas.push(replacement);
    engine
        .process_order_book_deltas(&OrderBookDeltas::new(instrument_id, deltas))
        .unwrap();
    assert!(get_order_event_handler_messages(&handler).is_empty());
    assert_eq!(
        engine.get_book().best_ask_size(),
        Some(Quantity::from("8.000"))
    );

    process_buyer_trade(&mut engine, instrument_id, "2.000", "AFTER-SNAPSHOT", 3);
    assert!(
        get_fill_quantities(&handler).is_empty(),
        "snapshot must preserve the visible queue ahead"
    );
    process_l3_ask_delta(
        &mut engine,
        instrument_id,
        BookAction::Delete,
        1,
        "8.000",
        4,
    );
    process_buyer_trade(&mut engine, instrument_id, "3.000", "AFTER-DELETE", 5);

    assert_eq!(get_fill_quantities(&handler), vec![Quantity::from("3.000")]);
    let cache = cache.borrow();
    let order = cache
        .order(&ClientOrderId::from("O-19700101-000000-001-001-1"))
        .unwrap();
    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(order.filled_qty(), Quantity::from("3.000"));
    assert_eq!(order.leaves_qty(), Quantity::from("2.000"));
    assert!(engine.order_exists(order.client_order_id()));
}

#[rstest]
#[case::price(
    Price::from("100.0"),
    Quantity::from("3.000"),
    "Invalid delta order price precision 1, expected 2 for ETHUSDT-PERP.BINANCE"
)]
#[case::size(
    Price::from("100.00"),
    Quantity::from("3.00"),
    "Invalid delta order size precision 2, expected 3 for ETHUSDT-PERP.BINANCE"
)]
fn test_book_batch_invalid_later_row_preserves_market_and_queue(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] price: Price,
    #[case] size: Quantity,
    #[case] reason: &str,
) {
    let instrument_id = instrument_eth_usdt.id();
    let (mut engine, _cache, handler) = get_l3_queue_position_engine(instrument_eth_usdt);
    process_l3_ask_delta(&mut engine, instrument_id, BookAction::Add, 1, "10.000", 1);
    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);
    let batch = OrderBookDeltas::new(
        instrument_id,
        vec![
            OrderBookDelta::clear(instrument_id, 2, UnixNanos::from(2), UnixNanos::from(2)),
            OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                BookOrder::new(OrderSide::Sell, price, size, 2),
                0,
                3,
                UnixNanos::from(3),
                UnixNanos::from(3),
            ),
        ],
    );
    let error = engine.process_order_book_deltas(&batch).unwrap_err();

    assert_eq!(error.to_string(), reason);
    assert_eq!(engine.best_ask_price(), Some(Price::from("100.00")));
    assert_eq!(
        engine.get_book().best_ask_size(),
        Some(Quantity::from("10.000"))
    );
    assert_eq!(engine.get_book().sequence, 1);
    assert_eq!(engine.get_core().ask, Some(Price::from("100.00")));
    assert!(get_order_event_handler_messages(&handler).is_empty());
    process_buyer_trade(&mut engine, instrument_id, "10.000", "EXACT-QUEUE", 4);
    assert!(get_fill_quantities(&handler).is_empty());
    process_buyer_trade(&mut engine, instrument_id, "2.000", "EXCESS", 5);
    assert_eq!(get_fill_quantities(&handler), vec![Quantity::from("2.000")]);
}

#[rstest]
fn test_l1_depth_snapshot_resolves_pending_queue(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let instrument_id = instrument_eth_usdt.id();
    let (mut engine, _cache, handler) = get_l1_queue_position_engine(instrument_eth_usdt);
    engine.process_quote_tick(&QuoteTick::new(
        instrument_id,
        Price::from("98.00"),
        Price::from("99.00"),
        Quantity::from("4.000"),
        Quantity::from("7.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    ));
    rest_sell_limit_at_100(&mut engine, instrument_id, account_id, "5.000");
    clear_order_event_handler_messages(&handler);
    let mut bids = [BookOrder::default(); DEPTH10_LEN];
    let mut asks = [BookOrder::default(); DEPTH10_LEN];
    bids[0] = BookOrder::new(
        OrderSide::Buy,
        Price::from("98.00"),
        Quantity::from("4.000"),
        1,
    );
    asks[0] = BookOrder::new(
        OrderSide::Sell,
        Price::from("100.00"),
        Quantity::from("3.000"),
        2,
    );
    engine
        .process_order_book_depth(&OrderBookDepth::new(
            instrument_id,
            bids,
            asks,
            [0; DEPTH10_LEN],
            [0; DEPTH10_LEN],
            0,
            2,
            UnixNanos::from(2),
            UnixNanos::from(2),
        ))
        .unwrap();
    process_buyer_trade(&mut engine, instrument_id, "3.000", "DEPTH-QUEUE", 3);
    assert!(get_fill_quantities(&handler).is_empty());
    process_buyer_trade(&mut engine, instrument_id, "2.000", "DEPTH-EXCESS", 4);
    assert_eq!(get_fill_quantities(&handler), vec![Quantity::from("2.000")]);
}

#[rstest]
#[case(OrderSide::Buy, "99.50")]
#[case(OrderSide::Sell, "100.50")]
fn test_fill_model_replacement_changes_spread_matching_and_limit_depth(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] side: OrderSide,
    #[case] expected_price: &str,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache.clone()),
        None,
        None,
    );

    for (book_side, price, size, id) in [
        (OrderSide::Buy, "99.00", "7.000", 1),
        (OrderSide::Sell, "101.00", "9.000", 2),
    ] {
        engine
            .process_order_book_delta(
                &OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
                    .book_action(BookAction::Add)
                    .book_order(BookOrder::new(
                        book_side,
                        Price::from(price),
                        Quantity::from(size),
                        id,
                    ))
                    .build(),
            )
            .unwrap();
    }
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .side(side)
        .quantity(Quantity::from("5.000"))
        .price(Price::from("100.00"))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&handler);
    engine.iterate(UnixNanos::from(1), AggressorSide::NoAggressor);
    assert!(get_order_event_handler_messages(&handler).is_empty());
    let mut book = OrderBook::new(instrument_eth_usdt.id(), BookType::L2_MBP);
    book.add(
        BookOrder::new(
            OrderCore::opposite_side(side),
            Price::from(expected_price),
            Quantity::from("2.000"),
            1,
        ),
        0,
        1,
        UnixNanos::from(1),
    );
    engine.set_fill_model(FillModelHandle::new(SyntheticLimitFillModel { book }));
    engine.iterate(UnixNanos::from(2), AggressorSide::NoAggressor);
    engine.set_fill_model(FillModelHandle::default());
    engine.iterate(UnixNanos::from(3), AggressorSide::NoAggressor);

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(events.len(), 1);
    let OrderEventAny::Filled(fill) = &events[0] else {
        panic!("Expected synthetic fill")
    };
    assert_eq!(fill.client_order_id, order.client_order_id());
    assert_eq!(fill.order_side, side);
    assert_eq!(fill.last_px, Price::from(expected_price));
    assert_eq!(fill.last_qty, Quantity::from("2.000"));
    assert_eq!(fill.liquidity_side, LiquiditySide::Maker);
    assert!(
        !engine
            .get_core()
            .is_limit_fillable(side, Price::from("100.00"))
    );
    let cache = cache.borrow();
    let cached = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(cached.status(), OrderStatus::PartiallyFilled);
    assert_eq!(cached.filled_qty(), Quantity::from("2.000"));
    assert_eq!(cached.leaves_qty(), Quantity::from("3.000"));
    assert_eq!(engine.best_bid_price(), Some(Price::from("99.00")));
    assert_eq!(engine.best_ask_price(), Some(Price::from("101.00")));
}

struct SyntheticLimitFillModel {
    book: OrderBook,
}

impl FillModel for SyntheticLimitFillModel {
    fn is_limit_filled(&mut self) -> anyhow::Result<bool> {
        Ok(true)
    }
    fn is_slipped(&mut self) -> anyhow::Result<bool> {
        Ok(false)
    }
    fn fill_limit_inside_spread(&self) -> anyhow::Result<bool> {
        Ok(true)
    }
    fn get_orderbook_for_fill_simulation(
        &mut self,
        _instrument: &InstrumentAny,
        _order: &OrderAny,
        _best_bid: Option<Price>,
        _best_ask: Option<Price>,
    ) -> anyhow::Result<Option<OrderBook>> {
        Ok(Some(self.book.clone()))
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "rstest strips function attributes; cases vary account, inventory, order type, OMS, quantity units, and spawn"
)]
mod cash_sells {
    use super::*;

    #[rstest]
    #[case::equity(InstrumentAny::Equity(equity_aapl()))]
    #[case::binary_option(InstrumentAny::BinaryOption(binary_option()))]
    fn test_cash_hedging_spawned_market_sell_does_not_open_short(
        account_id: AccountId,
        #[case] instrument: InstrumentAny,
    ) {
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        cache
            .borrow_mut()
            .add_account(CashAccount::default().into())
            .unwrap();

        let mut engine = OrderMatchingEngine::new(
            instrument.clone(),
            1,
            FillModelHandle::default(),
            FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
            BookType::L1_MBP,
            OmsType::Hedging,
            AccountType::Cash,
            Rc::new(RefCell::new(VirtualClock::new())),
            cache.clone(),
            OrderMatchingEngineConfig::default(),
        );
        let pending = Rc::new(RefCell::new(Vec::new()));
        let events = pending.clone();
        engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
        let bid = Price::from_decimal_dp(dec!(0.49), instrument.price_precision()).unwrap();
        let ask = Price::from_decimal_dp(dec!(0.51), instrument.price_precision()).unwrap();
        let quantity = Quantity::from_decimal_dp(dec!(5), instrument.size_precision()).unwrap();
        let slice_quantity =
            Quantity::from_decimal_dp(dec!(3), instrument.size_precision()).unwrap();
        engine.process_quote_tick(&QuoteTick::new(
            instrument.id(),
            bid,
            ask,
            quantity,
            quantity,
            UnixNanos::from(1),
            UnixNanos::from(1),
        ));
        let primary_id = ClientOrderId::from("CASH-SELL-PRIMARY");
        let position_id = PositionId::from("P-CASH-LONG");
        let exec_algorithm_id = ExecAlgorithmId::from("TWAP");
        let primary = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(slice_quantity + slice_quantity)
            .client_order_id(primary_id)
            .exec_algorithm_id(exec_algorithm_id)
            .exec_spawn_id(primary_id)
            .build();
        let opening_fill = build_order_filled(
            primary.trader_id(),
            primary.strategy_id(),
            instrument.id(),
            ClientOrderId::from("CASH-LONG-OPEN"),
            VenueOrderId::from("V-CASH-LONG-OPEN"),
            account_id,
            TradeId::from("T-CASH-LONG-OPEN"),
            OrderSide::Buy,
            OrderType::Market,
            quantity,
            ask,
            instrument.quote_currency(),
            LiquiditySide::Taker,
            Some(position_id),
            Some(Money::zero(instrument.quote_currency())),
        );
        cache
            .borrow_mut()
            .add_position(&Position::new(&instrument, opening_fill), OmsType::Hedging)
            .unwrap();
        cache
            .borrow_mut()
            .add_order(primary.clone(), Some(position_id), None, false)
            .unwrap();

        let mut execution = ExecutionEngine::new(
            Rc::new(RefCell::new(VirtualClock::new())),
            cache.clone(),
            None,
        );
        execution.register_oms_type(primary.strategy_id(), OmsType::Hedging);
        let mut outcomes = Vec::new();

        for client_order_id in [
            ClientOrderId::from("CASH-SELL-SLICE-1"),
            ClientOrderId::from("CASH-SELL-SLICE-2"),
        ] {
            let mut slice = OrderTestBuilder::new(OrderType::Market)
                .instrument_id(instrument.id())
                .side(OrderSide::Sell)
                .quantity(slice_quantity)
                .client_order_id(client_order_id)
                .exec_algorithm_id(exec_algorithm_id)
                .exec_spawn_id(primary_id)
                .build();
            slice
                .apply(TestOrderEventStubs::submitted(&slice, account_id))
                .unwrap();
            cache
                .borrow_mut()
                .add_order(slice.clone(), None, None, false)
                .unwrap();
            let expected_reason = Ustr::from(&format!(
                "Short selling not permitted on a CASH account with position None and order {slice}"
            ));
            engine.process_order(&mut slice, account_id);

            for event in pending.borrow_mut().drain(..) {
                execution.process(&event);
                outcomes.push((event, expected_reason));
            }
        }

        let cache = cache.borrow();
        assert_eq!(outcomes.len(), 2);

        for ((event, expected_reason), client_order_id) in outcomes.iter().zip([
            ClientOrderId::from("CASH-SELL-SLICE-1"),
            ClientOrderId::from("CASH-SELL-SLICE-2"),
        ]) {
            let OrderEventAny::Rejected(rejected) = event else {
                panic!("Expected OrderRejected, was {event:?}");
            };

            assert_eq!(rejected.client_order_id, client_order_id);
            assert_eq!(rejected.reason, *expected_reason);
            assert_eq!(
                cache.order(&client_order_id).unwrap().status(),
                OrderStatus::Rejected
            );
            assert_eq!(
                cache.order(&client_order_id).unwrap().filled_qty(),
                Quantity::zero(instrument.size_precision())
            );
            assert_eq!(cache.position_id(&client_order_id), None);
        }

        assert_eq!(cache.order(&primary_id).unwrap().position_id(), None);
        assert_eq!(cache.position_id(&primary_id), Some(&position_id));
        assert_eq!(cache.positions_total_count(None, None, None, None, None), 1);
        assert_eq!(cache.position(&position_id).unwrap().quantity, quantity);
        assert_eq!(
            cache.position(&position_id).unwrap().side,
            PositionSide::Long
        );
    }

    #[rstest]
    #[case::cash_short_rejected(AccountType::Cash, None, "5.00", false, true)]
    #[case::margin_short_fills(AccountType::Margin, None, "5.00", false, false)]
    #[case::cash_long_reduced(AccountType::Cash, Some((OrderSide::Buy, "5.00")), "4.00", false, false)]
    #[case::cash_long_closed(AccountType::Cash, Some((OrderSide::Buy, "5.00")), "5.00", false, false)]
    #[case::cash_long_oversold_rejected(AccountType::Cash, Some((OrderSide::Buy, "5.00")), "6.00", false, true)]
    #[case::cash_reduce_only_long_reduced(AccountType::Cash, Some((OrderSide::Buy, "5.00")), "4.00", true, false)]
    #[case::cash_reduce_only_long_closed(AccountType::Cash, Some((OrderSide::Buy, "5.00")), "5.00", true, false)]
    #[case::cash_reduce_only_long_oversold_rejected(
    AccountType::Cash,
    Some((OrderSide::Buy, "5.00")),
    "6.00",
    true,
    true
)]
    #[case::margin_long_oversold_fills(AccountType::Margin, Some((OrderSide::Buy, "5.00")), "6.00", false, false)]
    #[case::cash_short_increased_rejected(AccountType::Cash, Some((OrderSide::Sell, "5.00")), "4.00", false, true)]
    #[case::margin_short_increased_fills(AccountType::Margin, Some((OrderSide::Sell, "5.00")), "4.00", false, false)]
    fn test_process_order_binary_option_sell(
        order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
        account_id: AccountId,
        #[case] account_type: AccountType,
        #[case] opening_position: Option<(OrderSide, &str)>,
        #[case] order_quantity: &str,
        #[case] reduce_only: bool,
        #[case] rejected: bool,
        #[values(OrderType::Market, OrderType::Limit)] order_type: OrderType,
        #[values(OmsType::Netting, OmsType::Hedging)] oms_type: OmsType,
        #[values(false, true)] quote_quantity: bool,
        #[values(false, true)] exec_spawn: bool,
    ) {
        let instrument = InstrumentAny::BinaryOption(binary_option());
        let cache = Rc::new(RefCell::new(Cache::default()));

        let order_event_handler = if quote_quantity {
            order_event_handler_with_cache(cache.clone())
        } else {
            order_event_handler
        };

        let matching_engine = OrderMatchingEngine::new(
            instrument.clone(),
            1,
            FillModelHandle::default(),
            FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
            BookType::L1_MBP,
            oms_type,
            account_type,
            Rc::new(RefCell::new(VirtualClock::new())),
            cache.clone(),
            OrderMatchingEngineConfig {
                use_reduce_only: reduce_only,
                ..Default::default()
            },
        );

        let mut engine = CachingEngine {
            engine: matching_engine,
            cache: cache.clone(),
        };

        let quote = QuoteTick::new(
            instrument.id(),
            Price::from("0.490"),
            Price::from("0.510"),
            Quantity::from("100.00"),
            Quantity::from("100.00"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );
        engine.process_quote_tick(&quote);

        let mut order_builder = OrderTestBuilder::new(order_type);
        order_builder
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(if quote_quantity {
                Quantity::from_decimal_dp(
                    Quantity::from(order_quantity).as_decimal() * quote.bid_price.as_decimal(),
                    instrument.size_precision(),
                )
                .unwrap()
            } else {
                Quantity::from(order_quantity)
            })
            .quote_quantity(quote_quantity)
            .reduce_only(reduce_only);

        if order_type == OrderType::Limit {
            order_builder.price(quote.bid_price);
        }

        let primary_id = ClientOrderId::from("OPT-SELL-PRIMARY");

        if exec_spawn {
            order_builder.exec_spawn_id(primary_id);
        }

        let mut order = order_builder.build();
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();

        let position = opening_position.map(|(side, quantity)| {
            let position_id =
                PositionId::new(format!("{}-{}", instrument.id(), order.strategy_id()));
            let opening_fill = build_order_filled(
                order.trader_id(),
                order.strategy_id(),
                instrument.id(),
                ClientOrderId::from("OPT-OPEN-1"),
                VenueOrderId::from("OPT-OPEN-1"),
                account_id,
                TradeId::from("OPT-OPEN-1"),
                side,
                OrderType::Market,
                Quantity::from(quantity),
                quote.ask_price,
                instrument.quote_currency(),
                LiquiditySide::Taker,
                Some(position_id),
                Some(Money::zero(instrument.quote_currency())),
            );
            let position = Position::new(&instrument, opening_fill);
            cache
                .borrow_mut()
                .add_position(&position, oms_type)
                .unwrap();
            position
        });

        if exec_spawn {
            let primary = OrderTestBuilder::new(OrderType::Market)
                .instrument_id(instrument.id())
                .side(OrderSide::Sell)
                .quantity(order.quantity())
                .client_order_id(primary_id)
                .exec_spawn_id(primary_id)
                .build();
            cache
                .borrow_mut()
                .add_order(
                    primary,
                    position.as_ref().map(|position| position.id),
                    None,
                    false,
                )
                .unwrap();
        }

        cache
            .borrow_mut()
            .add_order(
                order.clone(),
                position.as_ref().map(|position| position.id),
                None,
                false,
            )
            .unwrap();

        let position_string = position
            .as_ref()
            .map_or("None".to_string(), |position| position.id.to_string());
        let expected_reason = Ustr::from(&format!(
            "Short selling not permitted on a CASH account with position {position_string} and order {order}"
        ));

        engine.process_order(&mut order, account_id);

        let saved_messages = get_order_event_handler_messages(&order_event_handler);

        if rejected {
            assert_eq!(saved_messages.len(), 1);

            let OrderEventAny::Rejected(event) = &saved_messages[0] else {
                panic!("Expected OrderRejected, was {:?}", saved_messages[0]);
            };

            assert_eq!(event.client_order_id, order.client_order_id());
            assert_eq!(event.reason, expected_reason);
            assert_eq!(order.filled_qty(), Quantity::from("0.00"));
            assert_eq!(engine.get_core().get_order(order.client_order_id()), None);
        } else {
            assert_eq!(
                saved_messages.len(),
                1 + usize::from(order_type == OrderType::Limit) + usize::from(quote_quantity)
            );

            if order_type == OrderType::Limit {
                assert_eq!(
                    saved_messages[usize::from(quote_quantity)].event_type(),
                    OrderEventType::Accepted
                );
            }

            let OrderEventAny::Filled(event) = saved_messages.last().unwrap() else {
                panic!("Expected OrderFilled, was {:?}", saved_messages.last());
            };

            assert_eq!(event.client_order_id, order.client_order_id());
            assert_eq!(event.instrument_id, instrument.id());
            assert_eq!(event.account_id, account_id);
            assert_eq!(event.order_side, OrderSide::Sell);
            assert_eq!(event.order_type, order_type);
            assert_eq!(event.last_qty, Quantity::from(order_quantity));
            assert_eq!(event.last_px, quote.bid_price);

            if matches!(
                (oms_type, order_type, account_type),
                (OmsType::Hedging, OrderType::Limit, AccountType::Cash)
            ) {
                assert_eq!(
                    event.position_id,
                    position.as_ref().map(|position| position.id)
                );
            }

            assert_eq!(event.currency, instrument.quote_currency());
            assert_eq!(
                event.commission,
                Some(Money::zero(instrument.quote_currency()))
            );
        }
    }
}

const BRACKET_ENTRY_ID: &str = "O-19700101-000000-001-001-1";
const BRACKET_SL_ID: &str = "O-19700101-000000-001-001-2";
const BRACKET_TP_ID: &str = "O-19700101-000000-001-001-3";
const BRACKET_EXPIRE_NS: u64 = 1_500_000_000_000_000_000;

#[rstest]
fn test_reduce_only_oto_fresh_position_tracks_parent_and_exit_fills(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(OmsType::Netting, OmsType::Hedging)] oms_type: OmsType,
    #[values(false, true)] deferred: bool,
    #[values(false, true)] stop: bool,
) {
    let orders = bracket_orders(
        &instrument_eth_usdt,
        "10.000",
        "1500.00",
        TimeInForce::Gtc,
        true,
    );
    let (mut engine, cache, handler) = bracket_margin_engine(
        &instrument_eth_usdt,
        orders[0].account_id().unwrap(),
        oms_type,
        BookType::L2_MBP,
        engine_config(),
    );
    submit_orders(&mut engine, account_id, orders.to_vec());
    clear_order_event_handler_messages(&handler);
    run_with_dispatch(&mut engine, deferred, |engine| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Sell,
            "1500.00",
            "2.000",
            1,
        );
    });

    {
        let cache = cache.borrow();
        let positions = cache.positions(None, Some(&instrument_eth_usdt.id()), None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].side, PositionSide::Long);
        assert_eq!(positions[0].quantity, Quantity::from("2.000"));

        for id in [BRACKET_SL_ID, BRACKET_TP_ID] {
            let order = cache.order(&ClientOrderId::from(id)).unwrap();
            assert_eq!(order.status(), OrderStatus::Accepted);
            assert_eq!(order.quantity(), Quantity::from("2.000"));
            assert_eq!(order.filled_qty(), Quantity::from("0.000"));
            assert_eq!(order.leaves_qty(), Quantity::from("2.000"));
        }
    }

    let entry_id = ClientOrderId::from(BRACKET_ENTRY_ID);
    let sl_id = ClientOrderId::from(BRACKET_SL_ID);
    let tp_id = ClientOrderId::from(BRACKET_TP_ID);
    assert_eq!(
        get_order_event_handler_messages(&handler)
            .iter()
            .map(|event| (event.event_type(), event.client_order_id()))
            .collect::<Vec<_>>(),
        vec![
            (OrderEventType::Filled, entry_id),
            (OrderEventType::Accepted, sl_id),
            (OrderEventType::Accepted, tp_id),
            (OrderEventType::Updated, sl_id),
            (OrderEventType::Updated, tp_id)
        ],
    );

    let (exit_id, sibling_id, exit_price) = if stop {
        (sl_id, tp_id, "50.00")
    } else {
        (tp_id, sl_id, "3000.00")
    };

    clear_order_event_handler_messages(&handler);
    run_with_dispatch(&mut engine, deferred, |engine| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Buy,
            exit_price,
            "1.000",
            2,
        );
    });

    {
        let cache = cache.borrow();
        let position_id = *cache.position_id(&entry_id).unwrap();
        assert_eq!(
            cache.position(&position_id).unwrap().quantity,
            Quantity::from("1.000")
        );
        let exit = cache.order(&exit_id).unwrap();
        let sibling = cache.order(&sibling_id).unwrap();
        assert_eq!(exit.status(), OrderStatus::PartiallyFilled);
        assert_eq!(exit.quantity(), Quantity::from("2.000"));
        assert_eq!(exit.filled_qty(), Quantity::from("1.000"));
        assert_eq!(exit.leaves_qty(), Quantity::from("1.000"));
        assert_eq!(sibling.quantity(), Quantity::from("1.000"));
        assert_eq!(sibling.filled_qty(), Quantity::from("0.000"));
        assert_eq!(sibling.leaves_qty(), Quantity::from("1.000"));
    }

    run_with_dispatch(&mut engine, deferred, |engine| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Sell,
            "1500.00",
            "3.000",
            3,
        );
    });

    {
        let cache = cache.borrow();
        let position_id = *cache.position_id(&entry_id).unwrap();
        assert_eq!(
            cache.position(&position_id).unwrap().quantity,
            Quantity::from("4.000")
        );
        let exit = cache.order(&exit_id).unwrap();
        let sibling = cache.order(&sibling_id).unwrap();
        assert_eq!(exit.quantity(), Quantity::from("5.000"));
        assert_eq!(exit.filled_qty(), Quantity::from("1.000"));
        assert_eq!(exit.leaves_qty(), Quantity::from("4.000"));
        assert_eq!(sibling.quantity(), Quantity::from("4.000"));
        assert_eq!(sibling.leaves_qty(), Quantity::from("4.000"));
    }

    clear_order_event_handler_messages(&handler);
    run_with_dispatch(&mut engine, deferred, |engine| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Buy,
            exit_price,
            "20.000",
            4,
        );
    });

    assert_eq!(
        get_order_event_handler_messages(&handler)
            .iter()
            .map(|event| (event.event_type(), event.client_order_id()))
            .collect::<Vec<_>>(),
        vec![
            (OrderEventType::Filled, exit_id),
            (OrderEventType::Canceled, sibling_id)
        ],
    );
    {
        let cache = cache.borrow();
        let positions = cache.positions(None, Some(&instrument_eth_usdt.id()), None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].side, PositionSide::Flat);
        assert_eq!(positions[0].quantity, Quantity::from("0.000"));
        let exit = cache.order(&exit_id).unwrap();
        assert_eq!(exit.status(), OrderStatus::Filled);
        assert_eq!(exit.quantity(), Quantity::from("5.000"));
        assert_eq!(exit.filled_qty(), Quantity::from("5.000"));
        assert_eq!(exit.leaves_qty(), Quantity::from("0.000"));
        assert_eq!(
            cache.order(&sibling_id).unwrap().status(),
            OrderStatus::Canceled
        );
    }

    clear_order_event_handler_messages(&handler);
    run_with_dispatch(&mut engine, deferred, |engine| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Buy,
            exit_price,
            "20.000",
            5,
        );
    });

    assert_eq!(
        get_order_event_handler_messages(&handler),
        Vec::<OrderEventAny>::new()
    );
}

#[rstest]
fn test_reduce_only_oto_fresh_position_closes_within_one_bar(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(OmsType::Netting, OmsType::Hedging)] oms_type: OmsType,
    #[values(false, true)] deferred: bool,
) {
    let config = OrderMatchingEngineConfig {
        bar_execution: true,
        bar_adaptive_high_low_ordering: true,
        ..engine_config()
    };

    let orders = bracket_orders(
        &instrument_eth_usdt,
        "10.000",
        "1500.00",
        TimeInForce::Gtc,
        true,
    );
    let (mut engine, cache, handler) = bracket_margin_engine(
        &instrument_eth_usdt,
        orders[0].account_id().unwrap(),
        oms_type,
        BookType::L1_MBP,
        config,
    );
    engine.process_quote_tick(&QuoteTick::new(
        instrument_eth_usdt.id(),
        Price::from("1999.00"),
        Price::from("2001.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::from(1),
        UnixNanos::from(1),
    ));
    submit_orders(&mut engine, account_id, orders.to_vec());
    clear_order_event_handler_messages(&handler);

    let bar = Bar::new(
        BarType::from(format!(
            "{}-1-MINUTE-LAST-EXTERNAL",
            instrument_eth_usdt.id()
        )),
        Price::from("2000.00"),
        Price::from("3000.00"),
        Price::from("1400.00"),
        Price::from("2500.00"),
        Quantity::from("8.000"),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    run_with_dispatch(&mut engine, deferred, |engine| engine.process_bar(&bar));
    let events = get_order_event_handler_messages(&handler);

    let fills: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => {
                Some((fill.client_order_id, fill.last_qty, fill.last_px))
            }
            _ => None,
        })
        .collect();

    assert_eq!(
        fills,
        vec![
            (
                ClientOrderId::from(BRACKET_ENTRY_ID),
                Quantity::from("2.000"),
                Price::from("1500.00")
            ),
            (
                ClientOrderId::from(BRACKET_TP_ID),
                Quantity::from("2.000"),
                Price::from("3000.00")
            )
        ]
    );
    assert_eq!(
        events
            .iter()
            .map(|event| (event.event_type(), event.client_order_id()))
            .collect::<Vec<_>>(),
        vec![
            (OrderEventType::Filled, BRACKET_ENTRY_ID.into()),
            (OrderEventType::Accepted, BRACKET_SL_ID.into()),
            (OrderEventType::Accepted, BRACKET_TP_ID.into()),
            (OrderEventType::Updated, BRACKET_SL_ID.into()),
            (OrderEventType::Updated, BRACKET_TP_ID.into()),
            (OrderEventType::Filled, BRACKET_TP_ID.into()),
            (OrderEventType::Canceled, BRACKET_SL_ID.into())
        ]
    );
    {
        let cache = cache.borrow();
        let positions = cache.positions(None, Some(&instrument_eth_usdt.id()), None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].side, PositionSide::Flat);
        assert_eq!(positions[0].quantity, Quantity::from("0.000"));
        assert_eq!(
            *cache
                .position_id(&ClientOrderId::from(BRACKET_TP_ID))
                .unwrap(),
            positions[0].id
        );
        let tp = cache.order(&ClientOrderId::from(BRACKET_TP_ID)).unwrap();
        assert_eq!(tp.status(), OrderStatus::Filled);
        assert_eq!(tp.quantity(), Quantity::from("2.000"));
        assert_eq!(tp.filled_qty(), Quantity::from("2.000"));
        assert_eq!(tp.leaves_qty(), Quantity::from("0.000"));
        assert_eq!(
            cache
                .order(&ClientOrderId::from(BRACKET_SL_ID))
                .unwrap()
                .status(),
            OrderStatus::Canceled
        );
    }

    clear_order_event_handler_messages(&handler);
    run_with_dispatch(&mut engine, deferred, |engine| engine.process_bar(&bar));
    let events = get_order_event_handler_messages(&handler);
    assert_eq!(events.len(), 1);

    let OrderEventAny::Filled(fill) = &events[0] else {
        panic!("Expected the working parent to fill again");
    };

    assert_eq!(fill.client_order_id, ClientOrderId::from(BRACKET_ENTRY_ID));
    assert_eq!(fill.last_qty, Quantity::from("2.000"));
    let cache = cache.borrow();
    let positions = cache.positions(None, Some(&instrument_eth_usdt.id()), None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].side, PositionSide::Long);
    assert_eq!(positions[0].quantity, Quantity::from("2.000"));
    assert_eq!(
        cache
            .order(&ClientOrderId::from(BRACKET_TP_ID))
            .unwrap()
            .status(),
        OrderStatus::Filled
    );
    assert_eq!(
        cache
            .order(&ClientOrderId::from(BRACKET_SL_ID))
            .unwrap()
            .status(),
        OrderStatus::Canceled
    );
}

#[rstest]
fn test_reduce_only_oto_deferred_hedging_keeps_parent_position(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] existing_position: bool,
) {
    let orders = bracket_orders(
        &instrument_eth_usdt,
        "10.000",
        "1500.00",
        TimeInForce::Gtc,
        true,
    );
    let (mut engine, cache, handler) = bracket_margin_engine(
        &instrument_eth_usdt,
        orders[0].account_id().unwrap(),
        OmsType::Hedging,
        BookType::L2_MBP,
        engine_config(),
    );
    let other_id = ClientOrderId::from("O-OTHER-POSITION");

    if existing_position {
        let mut other = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_eth_usdt.id())
            .side(OrderSide::Buy)
            .price(Price::from("1000.00"))
            .quantity(Quantity::from("1.000"))
            .client_order_id(other_id)
            .submit(true)
            .build();
        engine.process_order(&mut other, account_id);
        add_then_remove_liquidity(
            &mut engine,
            &instrument_eth_usdt,
            OrderSide::Sell,
            "1000.00",
            "1.000",
            1,
        );
    }

    submit_orders(&mut engine, account_id, orders.to_vec());
    clear_order_event_handler_messages(&handler);
    run_with_dispatch(&mut engine, true, |engine| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Sell,
            "1500.00",
            "2.000",
            2,
        );
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Sell,
            "1500.00",
            "3.000",
            3,
        );
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Buy,
            "3000.00",
            "20.000",
            4,
        );
    });

    let events = get_order_event_handler_messages(&handler);

    let fills: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => {
                Some((fill.client_order_id, fill.last_qty, fill.position_id))
            }
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 3);
    let position_id = fills[0].2.unwrap();
    assert_eq!(
        fills,
        vec![
            (
                BRACKET_ENTRY_ID.into(),
                Quantity::from("2.000"),
                Some(position_id)
            ),
            (
                BRACKET_ENTRY_ID.into(),
                Quantity::from("3.000"),
                Some(position_id)
            ),
            (
                BRACKET_TP_ID.into(),
                Quantity::from("5.000"),
                Some(position_id)
            )
        ]
    );
    let cache = cache.borrow();
    assert_eq!(
        cache.positions_total_count(None, None, None, None, None),
        1 + usize::from(existing_position)
    );
    let position = cache.position(&position_id).unwrap();
    assert_eq!(position.side, PositionSide::Flat);
    assert_eq!(position.quantity, Quantity::from("0.000"));
    assert_eq!(
        *cache
            .position_id(&ClientOrderId::from(BRACKET_TP_ID))
            .unwrap(),
        position_id
    );

    if existing_position {
        let other_position_id = *cache.position_id(&other_id).unwrap();
        let other = cache.position(&other_position_id).unwrap();
        assert_eq!(other.side, PositionSide::Long);
        assert_eq!(other.quantity, Quantity::from("1.000"));
        assert_ne!(other_position_id, position_id);
    }

    let tp = cache.order(&ClientOrderId::from(BRACKET_TP_ID)).unwrap();
    assert_eq!(tp.status(), OrderStatus::Filled);
    assert_eq!(tp.quantity(), Quantity::from("5.000"));
    assert_eq!(tp.filled_qty(), Quantity::from("5.000"));
    assert_eq!(tp.leaves_qty(), Quantity::from("0.000"));
    assert_eq!(
        cache
            .order(&ClientOrderId::from(BRACKET_SL_ID))
            .unwrap()
            .status(),
        OrderStatus::Canceled
    );
}

#[rstest]
#[case::reduce_only(true, true, "2.000", OrderStatus::Accepted)]
#[case::enforcement_disabled(false, true, "10.000", OrderStatus::Rejected)]
#[case::generic_children(true, false, "10.000", OrderStatus::Accepted)]
fn test_oto_fresh_child_sizing_respects_reduce_only_enforcement(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] use_reduce_only: bool,
    #[case] reduce_only: bool,
    #[case] expected: &str,
    #[case] expected_status: OrderStatus,
    #[values(false, true)] deferred: bool,
) {
    let orders = bracket_orders(
        &instrument_eth_usdt,
        "10.000",
        "1500.00",
        TimeInForce::Gtc,
        reduce_only,
    );

    let config = OrderMatchingEngineConfig {
        use_reduce_only,
        ..engine_config()
    };

    let (mut engine, cache, handler) = bracket_margin_engine(
        &instrument_eth_usdt,
        orders[0].account_id().unwrap(),
        OmsType::Netting,
        BookType::L2_MBP,
        config,
    );
    submit_orders(&mut engine, account_id, orders.to_vec());
    run_with_dispatch(&mut engine, deferred, |engine| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Sell,
            "1500.00",
            "2.000",
            1,
        );
    });

    let cache = cache.borrow();
    for id in [BRACKET_SL_ID, BRACKET_TP_ID] {
        let order = cache.order(&ClientOrderId::from(id)).unwrap();
        assert_eq!(order.status(), expected_status);
        assert_eq!(order.quantity(), Quantity::from(expected));
        assert_eq!(order.filled_qty(), Quantity::from("0.000"));
        assert_eq!(order.leaves_qty(), Quantity::from(expected));
    }

    let updates: Vec<_> = get_order_event_handler_messages(&handler)
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Updated(update) => Some((update.client_order_id, update.quantity)),
            _ => None,
        })
        .collect();

    assert_eq!(
        updates,
        if use_reduce_only && reduce_only {
            vec![
                (BRACKET_SL_ID.into(), Quantity::from("2.000")),
                (BRACKET_TP_ID.into(), Quantity::from("2.000")),
            ]
        } else {
            vec![]
        }
    );
}

#[rstest]
fn test_reduce_only_fill_resize_cancels_ouo_peer_without_surplus_update(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let orders = bracket_orders(
        &instrument_eth_usdt,
        "10.000",
        "1500.00",
        TimeInForce::Gtc,
        true,
    );
    let (mut engine, cache, handler) = bracket_margin_engine(
        &instrument_eth_usdt,
        orders[0].account_id().unwrap(),
        OmsType::Netting,
        BookType::L2_MBP,
        engine_config(),
    );
    submit_orders(&mut engine, account_id, orders.to_vec());
    add_then_remove_liquidity(
        &mut engine,
        &instrument_eth_usdt,
        OrderSide::Sell,
        "1500.00",
        "2.000",
        1,
    );
    let tp_id = ClientOrderId::from(BRACKET_TP_ID);
    let sl_id = ClientOrderId::from(BRACKET_SL_ID);
    let mut modify = modify_bracket_entry(&instrument_eth_usdt, Some("10.000"), None);
    modify.client_order_id = tp_id;
    engine.process_modify(&modify, account_id);
    assert_eq!(
        cache.borrow().order(&tp_id).unwrap().quantity(),
        Quantity::from("10.000")
    );
    assert_eq!(
        cache.borrow().order(&sl_id).unwrap().quantity(),
        Quantity::from("10.000")
    );
    clear_order_event_handler_messages(&handler);
    run_with_dispatch(&mut engine, deferred, |engine| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Buy,
            "3000.00",
            "20.000",
            2,
        );
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        events
            .iter()
            .map(|event| (event.event_type(), event.client_order_id()))
            .collect::<Vec<_>>(),
        vec![
            (OrderEventType::Updated, tp_id),
            (OrderEventType::Filled, tp_id),
            (OrderEventType::Canceled, sl_id)
        ]
    );

    let OrderEventAny::Updated(update) = events[0] else {
        panic!("Expected the fill quantity cap");
    };

    assert_eq!(update.quantity, Quantity::from("2.000"));
    let cache = cache.borrow();
    let position_id = *cache
        .position_id(&ClientOrderId::from(BRACKET_ENTRY_ID))
        .unwrap();
    let position = cache.position(&position_id).unwrap();
    assert_eq!(position.side, PositionSide::Flat);
    assert_eq!(position.quantity, Quantity::from("0.000"));
    let tp = cache.order(&tp_id).unwrap();
    assert_eq!(tp.status(), OrderStatus::Filled);
    assert_eq!(tp.quantity(), Quantity::from("2.000"));
    assert_eq!(tp.filled_qty(), Quantity::from("2.000"));
    assert_eq!(tp.leaves_qty(), Quantity::from("0.000"));
    let sl = cache.order(&sl_id).unwrap();
    assert_eq!(sl.status(), OrderStatus::Canceled);
    assert_eq!(sl.quantity(), Quantity::from("10.000"));
    assert_eq!(sl.filled_qty(), Quantity::from("0.000"));
    assert_eq!(sl.leaves_qty(), Quantity::from("10.000"));
}

#[rstest]
fn test_reduce_only_oto_market_parent_preserves_hedging_position(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
    #[values(false, true)] existing_position: bool,
) {
    let mut orders = bracket_orders(
        &instrument_eth_usdt,
        "10.000",
        "1500.00",
        TimeInForce::Gtc,
        true,
    );
    orders[0] = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.000"))
        .client_order_id(BRACKET_ENTRY_ID.into())
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![BRACKET_SL_ID.into(), BRACKET_TP_ID.into()])
        .submit(true)
        .build();
    let (mut engine, cache, handler) = bracket_margin_engine(
        &instrument_eth_usdt,
        orders[0].account_id().unwrap(),
        OmsType::Hedging,
        BookType::L2_MBP,
        engine_config(),
    );
    let other_id = ClientOrderId::from("MARKET-PARENT-OTHER");

    if existing_position {
        let mut other = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_eth_usdt.id())
            .side(OrderSide::Buy)
            .price(Price::from("1000.00"))
            .quantity(Quantity::from("1.000"))
            .client_order_id(other_id)
            .submit(true)
            .build();
        engine.process_order(&mut other, account_id);
        add_then_remove_liquidity(
            &mut engine,
            &instrument_eth_usdt,
            OrderSide::Sell,
            "1000.00",
            "1.000",
            1,
        );
    }

    let ask = OrderBookDeltaTestBuilder::new(instrument_eth_usdt.id())
        .book_action(BookAction::Add)
        .book_order(BookOrder::new(
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("2.000"),
            2,
        ))
        .build();
    engine.process_order_book_delta(&ask).unwrap();
    clear_order_event_handler_messages(&handler);
    run_with_dispatch(&mut engine, deferred, |engine| {
        submit_orders(engine, account_id, orders.to_vec());
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Buy,
            "3000.00",
            "20.000",
            3,
        );
    });

    let entry_id = ClientOrderId::from(BRACKET_ENTRY_ID);
    let tp_id = ClientOrderId::from(BRACKET_TP_ID);
    let sl_id = ClientOrderId::from(BRACKET_SL_ID);
    let events = get_order_event_handler_messages(&handler);

    let fills: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some((
                fill.client_order_id,
                fill.last_qty,
                fill.last_px,
                fill.position_id,
            )),
            _ => None,
        })
        .collect();

    let cache = cache.borrow();
    let position_id = *cache.position_id(&entry_id).unwrap();
    let position = cache.position(&position_id).unwrap();
    assert_eq!(position.side, PositionSide::Flat);
    assert_eq!(position.quantity, Quantity::from("0.000"));
    assert_eq!(
        fills,
        vec![
            (
                entry_id,
                Quantity::from("2.000"),
                Price::from("1500.00"),
                None
            ),
            (
                tp_id,
                Quantity::from("2.000"),
                Price::from("3000.00"),
                if deferred { None } else { Some(position_id) }
            ),
        ]
    );
    assert_eq!(
        events
            .iter()
            .map(|event| (event.event_type(), event.client_order_id()))
            .collect::<Vec<_>>(),
        vec![
            (OrderEventType::Filled, entry_id),
            (OrderEventType::Accepted, sl_id),
            (OrderEventType::Accepted, tp_id),
            (OrderEventType::Updated, sl_id),
            (OrderEventType::Updated, tp_id),
            (OrderEventType::Filled, tp_id),
            (OrderEventType::Canceled, sl_id),
        ]
    );
    assert_eq!(
        cache.positions_total_count(None, None, None, None, None),
        1 + usize::from(existing_position)
    );

    for (id, status, filled, leaves) in [
        (tp_id, OrderStatus::Filled, "2.000", "0.000"),
        (sl_id, OrderStatus::Canceled, "0.000", "2.000"),
    ] {
        let order = cache.order(&id).unwrap();
        assert_eq!(order.status(), status);
        assert_eq!(order.quantity(), Quantity::from("2.000"));
        assert_eq!(order.filled_qty(), Quantity::from(filled));
        assert_eq!(order.leaves_qty(), Quantity::from(leaves));
        assert_eq!(cache.position_id(&id), Some(&position_id));
    }

    if existing_position {
        let other_position_id = *cache.position_id(&other_id).unwrap();
        assert_ne!(other_position_id, position_id);
        let other = cache.position(&other_position_id).unwrap();
        assert_eq!(other.side, PositionSide::Long);
        assert_eq!(other.quantity, Quantity::from("1.000"));
    }
}

#[rstest]
fn test_reduce_only_oto_deferred_netting_preserves_existing_exposure(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
    #[values(false, true)] closed_position: bool,
) {
    let orders = bracket_orders(
        &instrument_eth_usdt,
        "10.000",
        "1500.00",
        TimeInForce::Gtc,
        true,
    );
    let (mut engine, cache, handler) = bracket_margin_engine(
        &instrument_eth_usdt,
        orders[0].account_id().unwrap(),
        OmsType::Netting,
        BookType::L2_MBP,
        engine_config(),
    );
    let open_id = ClientOrderId::from("EXISTING-NETTING-LONG");
    let mut opening = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .client_order_id(open_id)
        .side(OrderSide::Buy)
        .price(Price::from("1000.00"))
        .quantity(Quantity::from("5.000"))
        .submit(true)
        .build();
    engine.process_order(&mut opening, account_id);
    add_then_remove_liquidity(
        &mut engine,
        &instrument_eth_usdt,
        OrderSide::Sell,
        "1000.00",
        "5.000",
        1,
    );
    let position_id = *cache.borrow().position_id(&open_id).unwrap();

    if closed_position {
        let mut closing = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_eth_usdt.id())
            .client_order_id(ClientOrderId::from("EXISTING-NETTING-CLOSE"))
            .side(OrderSide::Sell)
            .price(Price::from("1000.00"))
            .quantity(Quantity::from("5.000"))
            .reduce_only(true)
            .submit(true)
            .build();
        engine.process_order(&mut closing, account_id);
        add_then_remove_liquidity(
            &mut engine,
            &instrument_eth_usdt,
            OrderSide::Buy,
            "1000.00",
            "5.000",
            4,
        );
        assert_eq!(
            cache.borrow().position(&position_id).unwrap().side,
            PositionSide::Flat
        );
    }

    submit_orders(&mut engine, account_id, orders.to_vec());
    clear_order_event_handler_messages(&handler);
    run_with_dispatch(&mut engine, deferred, |engine| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Sell,
            "1500.00",
            "2.000",
            2,
        );
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Buy,
            "3000.00",
            "20.000",
            3,
        );
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        events
            .iter()
            .map(|event| (event.event_type(), event.client_order_id()))
            .collect::<Vec<_>>(),
        vec![
            (OrderEventType::Filled, BRACKET_ENTRY_ID.into()),
            (OrderEventType::Accepted, BRACKET_SL_ID.into()),
            (OrderEventType::Accepted, BRACKET_TP_ID.into()),
            (OrderEventType::Updated, BRACKET_SL_ID.into()),
            (OrderEventType::Updated, BRACKET_TP_ID.into()),
            (OrderEventType::Filled, BRACKET_TP_ID.into()),
            (OrderEventType::Canceled, BRACKET_SL_ID.into()),
        ]
    );
    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) =>
                    Some((fill.client_order_id, fill.last_qty, fill.last_px)),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![
            (
                BRACKET_ENTRY_ID.into(),
                Quantity::from("2.000"),
                Price::from("1500.00")
            ),
            (
                BRACKET_TP_ID.into(),
                Quantity::from("2.000"),
                Price::from("3000.00")
            ),
        ]
    );
    let cache = cache.borrow();
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 1);
    let position = cache.position(&position_id).unwrap();
    assert_eq!(
        position.side,
        if closed_position {
            PositionSide::Flat
        } else {
            PositionSide::Long
        }
    );
    assert_eq!(
        position.quantity,
        Quantity::from(if closed_position { "0.000" } else { "5.000" })
    );

    for (id, status, filled, leaves) in [
        (BRACKET_TP_ID, OrderStatus::Filled, "2.000", "0.000"),
        (BRACKET_SL_ID, OrderStatus::Canceled, "0.000", "2.000"),
    ] {
        let order = cache.order(&ClientOrderId::from(id)).unwrap();
        assert_eq!(order.status(), status);
        assert_eq!(order.quantity(), Quantity::from("2.000"));
        assert_eq!(order.filled_qty(), Quantity::from(filled));
        assert_eq!(order.leaves_qty(), Quantity::from(leaves));
        assert_eq!(
            cache.position_id(&ClientOrderId::from(id)),
            Some(&position_id)
        );
    }
}

#[rstest]
fn test_reduce_only_ouo_fill_keeps_peer_hedging_position(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let account = AccountId::from("ACCOUNT-001");
    let (mut engine, cache, handler) = bracket_margin_engine(
        &instrument_eth_usdt,
        account,
        OmsType::Hedging,
        BookType::L2_MBP,
        engine_config(),
    );
    let opening_ids = [
        ClientOrderId::from("LONG-OPEN"),
        ClientOrderId::from("SHORT-OPEN"),
    ];

    for (id, side, price, quantity) in [
        (opening_ids[0], OrderSide::Buy, "1000.00", "7.000"),
        (opening_ids[1], OrderSide::Sell, "2000.00", "5.000"),
    ] {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_eth_usdt.id())
            .client_order_id(id)
            .side(side)
            .price(Price::from(price))
            .quantity(Quantity::from(quantity))
            .submit(true)
            .build();
        engine.process_order(&mut order, account_id);
        add_then_remove_liquidity(
            &mut engine,
            &instrument_eth_usdt,
            side.opposite(),
            price,
            quantity,
            1,
        );
    }

    let position_ids = opening_ids.map(|id| *cache.borrow().position_id(&id).unwrap());
    let exit_ids = [
        ClientOrderId::from("SHORT-EXIT"),
        ClientOrderId::from("LONG-EXIT"),
    ];
    let mut exits = Vec::new();

    for (id, peer, side, price, position_id) in [
        (
            exit_ids[0],
            exit_ids[1],
            OrderSide::Buy,
            "1500.00",
            position_ids[1],
        ),
        (
            exit_ids[1],
            exit_ids[0],
            OrderSide::Sell,
            "3000.00",
            position_ids[0],
        ),
    ] {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_eth_usdt.id())
            .client_order_id(id)
            .side(side)
            .price(Price::from(price))
            .quantity(Quantity::from("5.000"))
            .reduce_only(true)
            .contingency_type(ContingencyType::Ouo)
            .linked_order_ids(vec![peer])
            .submit(true)
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), Some(position_id), None, false)
            .unwrap();
        exits.push(order);
    }

    for mut order in exits {
        engine.process_order(&mut order, account_id);
    }

    clear_order_event_handler_messages(&handler);
    run_with_dispatch(&mut engine, deferred, |engine| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Sell,
            "1500.00",
            "1.000",
            2,
        );
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        events
            .iter()
            .map(|event| (event.event_type(), event.client_order_id()))
            .collect::<Vec<_>>(),
        vec![
            (OrderEventType::Filled, exit_ids[0]),
            (OrderEventType::Updated, exit_ids[1])
        ]
    );

    let OrderEventAny::Updated(update) = events[1] else {
        panic!("Expected the OUO peer resize");
    };

    assert_eq!(update.quantity, Quantity::from("4.000"));
    let cache = cache.borrow();
    let short = cache.position(&position_ids[1]).unwrap();
    assert_eq!(short.side, PositionSide::Short);
    assert_eq!(short.quantity, Quantity::from("4.000"));
    let long = cache.position(&position_ids[0]).unwrap();
    assert_eq!(long.side, PositionSide::Long);
    assert_eq!(long.quantity, Quantity::from("7.000"));
    let peer = cache.order(&exit_ids[1]).unwrap();
    assert_eq!(peer.status(), OrderStatus::Accepted);
    assert_eq!(peer.quantity(), Quantity::from("4.000"));
    assert_eq!(peer.filled_qty(), Quantity::from("0.000"));
    assert_eq!(peer.leaves_qty(), Quantity::from("4.000"));
    assert_eq!(cache.position_id(&exit_ids[1]), Some(&position_ids[0]));
}

#[rstest]
fn test_reduce_only_unindexed_child_respects_disabled_contingencies(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let (mut engine, cache, handler) = bracket_margin_engine(
        &instrument_eth_usdt,
        AccountId::from("ACCOUNT-001"),
        OmsType::Hedging,
        BookType::L2_MBP,
        OrderMatchingEngineConfig {
            support_contingent_orders: false,
            ..engine_config()
        },
    );

    let open_id = ClientOrderId::from("UNINDEXED-CHILD-LONG");
    let mut opening = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .client_order_id(open_id)
        .side(OrderSide::Buy)
        .price(Price::from("1000.00"))
        .quantity(Quantity::from("5.000"))
        .submit(true)
        .build();
    engine.process_order(&mut opening, account_id);
    add_then_remove_liquidity(
        &mut engine,
        &instrument_eth_usdt,
        OrderSide::Sell,
        "1000.00",
        "5.000",
        1,
    );
    let position_id = *cache.borrow().position_id(&open_id).unwrap();
    let parent_id = ClientOrderId::from("UNFILLED-PARENT");
    let exit_id = ClientOrderId::from("UNINDEXED-CHILD-EXIT");
    let mut parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("500.00"))
        .quantity(Quantity::from("10.000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![exit_id])
        .submit(true)
        .build();
    engine.process_order(&mut parent, account_id);
    let mut exit = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .client_order_id(exit_id)
        .parent_order_id(parent_id)
        .side(OrderSide::Sell)
        .price(Price::from("3000.00"))
        .quantity(Quantity::from("3.000"))
        .reduce_only(true)
        .submit(true)
        .build();
    clear_order_event_handler_messages(&handler);
    run_with_dispatch(&mut engine, deferred, |engine| {
        engine.process_order(&mut exit, account_id);
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Buy,
            "3000.00",
            "3.000",
            2,
        );
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        events
            .iter()
            .map(|event| (event.event_type(), event.client_order_id()))
            .collect::<Vec<_>>(),
        vec![
            (OrderEventType::Accepted, exit_id),
            (OrderEventType::Filled, exit_id)
        ]
    );

    let OrderEventAny::Filled(fill) = &events[1] else {
        panic!("Expected the reduce-only exit fill");
    };

    assert_eq!(fill.last_qty, Quantity::from("3.000"));
    assert_eq!(fill.last_px, Price::from("3000.00"));
    assert_eq!(fill.position_id, Some(position_id));
    let cache = cache.borrow();
    let position = cache.position(&position_id).unwrap();
    assert_eq!(position.side, PositionSide::Long);
    assert_eq!(position.quantity, Quantity::from("2.000"));
    let exit = cache.order(&exit_id).unwrap();
    assert_eq!(exit.status(), OrderStatus::Filled);
    assert_eq!(exit.quantity(), Quantity::from("3.000"));
    assert_eq!(exit.filled_qty(), Quantity::from("3.000"));
    assert_eq!(exit.leaves_qty(), Quantity::from("0.000"));
    assert_eq!(cache.position_id(&exit_id), None);
    let parent = cache.order(&parent_id).unwrap();
    assert_eq!(parent.status(), OrderStatus::Accepted);
    assert_eq!(parent.quantity(), Quantity::from("10.000"));
    assert_eq!(parent.filled_qty(), Quantity::from("0.000"));
    assert_eq!(parent.leaves_qty(), Quantity::from("10.000"));
    assert_eq!(cache.position_id(&parent_id), None);
}

#[rstest]
fn test_reduce_only_linked_sync_respects_disabled_contingencies(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let (mut engine, cache, handler) = bracket_margin_engine(
        &instrument_eth_usdt,
        AccountId::from("ACCOUNT-001"),
        OmsType::Hedging,
        BookType::L2_MBP,
        OrderMatchingEngineConfig {
            support_contingent_orders: false,
            ..engine_config()
        },
    );

    let open_id = ClientOrderId::from("EXISTING-LONG");
    let mut opening = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .client_order_id(open_id)
        .side(OrderSide::Buy)
        .price(Price::from("1000.00"))
        .quantity(Quantity::from("7.000"))
        .submit(true)
        .build();
    engine.process_order(&mut opening, account_id);
    add_then_remove_liquidity(
        &mut engine,
        &instrument_eth_usdt,
        OrderSide::Sell,
        "1000.00",
        "7.000",
        1,
    );
    let position_id = *cache.borrow().position_id(&open_id).unwrap();
    let peer_id = ClientOrderId::from("EXISTING-EXIT");
    let mut peer = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .client_order_id(peer_id)
        .side(OrderSide::Sell)
        .price(Price::from("3000.00"))
        .quantity(Quantity::from("3.000"))
        .reduce_only(true)
        .submit(true)
        .build();
    peer.set_position_id(Some(position_id));
    cache
        .borrow_mut()
        .add_order(peer.clone(), Some(position_id), None, false)
        .unwrap();
    engine.process_order(&mut peer, account_id);
    let fresh_id = ClientOrderId::from("FRESH-ENTRY");
    let mut fresh = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_eth_usdt.id())
        .client_order_id(fresh_id)
        .side(OrderSide::Buy)
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("2.000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![peer_id])
        .submit(true)
        .build();
    engine.process_order(&mut fresh, account_id);
    clear_order_event_handler_messages(&handler);
    run_with_dispatch(&mut engine, deferred, |engine| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Sell,
            "1500.00",
            "2.000",
            2,
        );
    });

    assert_eq!(
        get_order_event_handler_messages(&handler)
            .iter()
            .map(|event| (event.event_type(), event.client_order_id()))
            .collect::<Vec<_>>(),
        vec![(OrderEventType::Filled, fresh_id)]
    );
    let cache = cache.borrow();
    let peer = cache.order(&peer_id).unwrap();
    assert_eq!(peer.status(), OrderStatus::Accepted);
    assert_eq!(peer.quantity(), Quantity::from("3.000"));
    assert_eq!(peer.filled_qty(), Quantity::from("0.000"));
    assert_eq!(peer.leaves_qty(), Quantity::from("3.000"));
    let existing = cache.position(&position_id).unwrap();
    assert_eq!(existing.side, PositionSide::Long);
    assert_eq!(existing.quantity, Quantity::from("7.000"));
    assert_eq!(cache.position_id(&peer_id), Some(&position_id));
    let fresh_position_id = *cache.position_id(&fresh_id).unwrap();
    assert_ne!(fresh_position_id, position_id);
    let fresh_position = cache.position(&fresh_position_id).unwrap();
    assert_eq!(fresh_position.side, PositionSide::Long);
    assert_eq!(fresh_position.quantity, Quantity::from("2.000"));
}

fn bracket_margin_engine(
    instrument: &InstrumentAny,
    account_id: AccountId,
    oms_type: OmsType,
    book_type: BookType,
    config: OrderMatchingEngineConfig,
) -> (
    CachingEngine,
    Rc<RefCell<Cache>>,
    TypedIntoMessageSavingHandler<OrderEventAny>,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    let mut state = margin_account_state();
    state.account_id = account_id;
    cache
        .borrow_mut()
        .add_account(MarginAccount::new(state, false).into())
        .unwrap();

    let mut execution = ExecutionEngine::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        None,
    );
    execution.register_oms_type(StrategyId::test_default(), oms_type);
    let execution = RefCell::new(execution);
    let messages = Rc::new(RefCell::new(Vec::new()));
    let saved = messages.clone();
    msgbus::register_order_event_endpoint(
        MessagingSwitchboard::exec_engine_process(),
        TypedIntoHandler::from(move |event: OrderEventAny| {
            execution.borrow_mut().process(&event);
            saved.borrow_mut().push(event);
        }),
    );

    let handler = TypedIntoMessageSavingHandler::new_with_messages(
        Some(Ustr::from("ExecEngine.process")),
        messages,
    );

    let engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        book_type,
        oms_type,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        config,
    );
    (
        CachingEngine {
            engine,
            cache: cache.clone(),
        },
        cache,
        handler,
    )
}

#[rstest]
fn test_ouo_full_fill_cancels_each_peer_once(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_position(cache.clone(), instrument_eth_usdt.clone());
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt.clone(),
        None,
        Some(cache),
        Some(AccountType::Margin),
        Some(engine_config()),
    );
    let ids = [
        ClientOrderId::from("OUO-A"),
        ClientOrderId::from("OUO-B"),
        ClientOrderId::from("OUO-C"),
    ];

    let orders = ids
        .into_iter()
        .zip(["3000.00", "4000.00", "5000.00"])
        .map(|(id, price)| {
            OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument_eth_usdt.id())
                .client_order_id(id)
                .side(OrderSide::Sell)
                .quantity(Quantity::from("2.000"))
                .price(Price::from(price))
                .contingency_type(ContingencyType::Ouo)
                .linked_order_ids(ids.into_iter().filter(|peer| *peer != id).collect())
                .submit(true)
                .build()
        })
        .collect();

    submit_orders(&mut engine, account_id, orders);
    clear_order_event_handler_messages(&handler);
    run_with_dispatch(&mut engine, deferred, |engine| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Buy,
            "3000.00",
            "2.000",
            1,
        );
    });

    let transitions: Vec<_> = get_order_event_handler_messages(&handler)
        .iter()
        .map(|event| (event.event_type(), event.client_order_id()))
        .collect();
    assert_eq!(
        transitions,
        vec![
            (OrderEventType::Filled, ids[0]),
            (OrderEventType::Canceled, ids[1]),
            (OrderEventType::Canceled, ids[2])
        ]
    );
}

// Entry BUY LIMIT as OTO, with a STOP_MARKET SL at 100 and a LIMIT TP at 3000 linked OUO as
// `OrderFactory.bracket` links them. That factory also makes the exits reduce-only, so fills
// resize them to the position; `reduce_only` selects that path.
fn bracket_orders(
    instrument: &InstrumentAny,
    quantity: &str,
    entry_price: &str,
    time_in_force: TimeInForce,
    reduce_only: bool,
) -> [OrderAny; 3] {
    let entry_id = ClientOrderId::from(BRACKET_ENTRY_ID);
    let sl_id = ClientOrderId::from(BRACKET_SL_ID);
    let tp_id = ClientOrderId::from(BRACKET_TP_ID);
    let quantity = Quantity::from(quantity);
    let price_precision = instrument.price_precision();
    let mut entry = OrderTestBuilder::new(OrderType::Limit);
    entry
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from(entry_price))
        .quantity(quantity)
        .time_in_force(time_in_force)
        .client_order_id(entry_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![sl_id, tp_id])
        .submit(true);

    if time_in_force == TimeInForce::Gtd {
        entry.expire_time(UnixNanos::from(BRACKET_EXPIRE_NS));
    }
    let sl = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .trigger_price(Price::new(100.0, price_precision))
        .quantity(quantity)
        .reduce_only(reduce_only)
        .client_order_id(sl_id)
        .parent_order_id(entry_id)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![tp_id])
        .submit(true)
        .build();
    let tp = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .price(Price::new(3000.0, price_precision))
        .quantity(quantity)
        .reduce_only(reduce_only)
        .client_order_id(tp_id)
        .parent_order_id(entry_id)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![sl_id])
        .submit(true)
        .build();
    [entry.build(), sl, tp]
}

// Applies order events to the cache and folds fills into the netting position, as the
// execution engine does, so fills can resize reduce-only orders to it
fn order_event_handler_with_position(
    cache: Rc<RefCell<Cache>>,
    instrument: InstrumentAny,
) -> TypedIntoMessageSavingHandler<OrderEventAny> {
    use nautilus_common::msgbus::typed_handler::TypedIntoHandler;

    let messages: Rc<RefCell<Vec<OrderEventAny>>> = Rc::new(RefCell::new(Vec::new()));
    let messages_for_handler = messages.clone();

    msgbus::register_order_event_endpoint(
        MessagingSwitchboard::exec_engine_process(),
        TypedIntoHandler::from(move |event: OrderEventAny| {
            let mut cache = cache.borrow_mut();
            let _ = cache.update_order(&event);

            if let OrderEventAny::Filled(mut fill) = event.clone() {
                let position_id =
                    PositionId::new(format!("{}-{}", fill.instrument_id, fill.strategy_id));
                fill.position_id = Some(position_id);

                if cache.position(&position_id).is_some() {
                    cache.update_position_from_fill(position_id, &fill).unwrap();
                } else {
                    let position = Position::new(&instrument, fill);
                    cache.add_position(&position, OmsType::Netting).unwrap();
                }
            }
            messages_for_handler.borrow_mut().push(event);
        }),
    );

    TypedIntoMessageSavingHandler::new_with_messages(
        Some(Ustr::from("ExecEngine.process")),
        messages,
    )
}

fn book_delta(
    instrument: &InstrumentAny,
    action: BookAction,
    side: OrderSide,
    price: &str,
    size: &str,
    order_id: u64,
) -> OrderBookDelta {
    OrderBookDeltaTestBuilder::new(instrument.id())
        .book_action(action)
        .book_order(BookOrder::new(
            side,
            Price::from(price),
            Quantity::from(size),
            order_id,
        ))
        .build()
}

// Adds book liquidity and removes it after matching, since fills do not consume it and later
// iterations would match it again
fn add_then_remove_liquidity(
    engine: &mut CachingEngine,
    instrument: &InstrumentAny,
    side: OrderSide,
    price: &str,
    size: &str,
    order_id: u64,
) {
    for action in [BookAction::Add, BookAction::Delete] {
        let delta = book_delta(instrument, action, side, price, size, order_id);
        engine.process_order_book_delta(&delta).unwrap();
    }
}

fn bracket_engine(
    instrument: &InstrumentAny,
    config: OrderMatchingEngineConfig,
) -> (
    CachingEngine,
    Rc<RefCell<Cache>>,
    TypedIntoMessageSavingHandler<OrderEventAny>,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_position(cache.clone(), instrument.clone());
    let engine = get_order_matching_engine_l2(
        instrument.clone(),
        None,
        Some(cache.clone()),
        None,
        Some(config),
    );
    (engine, cache, handler)
}

fn submit_orders(engine: &mut CachingEngine, account_id: AccountId, mut orders: Vec<OrderAny>) {
    // A released child must already be cached when its parent fills
    for order in &orders {
        cache_order(&engine.cache, order);
    }

    for order in &mut orders {
        engine.process_order(order, account_id);
    }
}

// Submits a 10.000 bracket entry at 1500.00, filling `filled` on submit
fn submit_bracket(
    instrument: &InstrumentAny,
    account_id: AccountId,
    config: OrderMatchingEngineConfig,
    filled: Option<&str>,
    time_in_force: TimeInForce,
    reduce_only: bool,
) -> (
    CachingEngine,
    Rc<RefCell<Cache>>,
    TypedIntoMessageSavingHandler<OrderEventAny>,
) {
    let (mut engine, cache, handler) = bracket_engine(instrument, config);
    let ask = |action, size| book_delta(instrument, action, OrderSide::Sell, "1500.00", size, 1);

    if let Some(filled) = filled {
        engine
            .process_order_book_delta(&ask(BookAction::Add, filled))
            .unwrap();
    }
    let orders = bracket_orders(instrument, "10.000", "1500.00", time_in_force, reduce_only);
    submit_orders(&mut engine, account_id, orders.to_vec());

    if let Some(filled) = filled {
        let entry_id = orders[0].client_order_id();
        let filled_qty = cache
            .borrow()
            .order(&entry_id)
            .map(|order| order.filled_qty());
        assert_eq!(filled_qty, Some(Quantity::from(filled)));
        engine
            .process_order_book_delta(&ask(BookAction::Delete, "0.000"))
            .unwrap();
    }
    (engine, cache, handler)
}

fn modify_bracket_entry(
    instrument: &InstrumentAny,
    quantity: Option<&str>,
    price: Option<&str>,
) -> ModifyOrder {
    ModifyOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument.id(),
        ClientOrderId::from(BRACKET_ENTRY_ID),
        Some(VenueOrderId::from("V1")),
        quantity.map(Quantity::from),
        price.map(Price::from),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn cancel_bracket_entry(instrument: &InstrumentAny) -> CancelOrder {
    cancel_bracket_order(instrument, BRACKET_ENTRY_ID)
}

fn cancel_bracket_order(instrument: &InstrumentAny, client_order_id: &str) -> CancelOrder {
    CancelOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument.id(),
        ClientOrderId::from(client_order_id),
        Some(VenueOrderId::from("V1")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

#[derive(Clone, Copy, Debug)]
enum BracketEntryClose {
    Cancel,
    Expire,
    ModifyToFilled,
}

fn close_bracket_entry(
    engine: &mut CachingEngine,
    instrument: &InstrumentAny,
    account_id: AccountId,
    close: BracketEntryClose,
    filled: &str,
) {
    match close {
        BracketEntryClose::Cancel => {
            engine.process_cancel(&cancel_bracket_entry(instrument), account_id);
        }
        BracketEntryClose::Expire => {
            let ts = UnixNanos::from(BRACKET_EXPIRE_NS + 1);
            engine.process_quote_tick(&QuoteTick::new(
                instrument.id(),
                Price::from("1490.00"),
                Price::from("1510.00"),
                Quantity::from("1.000"),
                Quantity::from("1.000"),
                ts,
                ts,
            ));
        }
        BracketEntryClose::ModifyToFilled => {
            let modify = modify_bracket_entry(instrument, Some(filled), None);
            engine.process_modify(&modify, account_id);
        }
    }
}

// Runs `action` with engine events queued until it returns, as the sandbox dispatches them,
// or dispatched immediately
fn run_with_dispatch(
    engine: &mut CachingEngine,
    deferred: bool,
    action: impl FnOnce(&mut CachingEngine),
) {
    let pending = Rc::new(RefCell::new(Vec::new()));

    if deferred {
        let events = pending.clone();
        engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
    }
    action(engine);

    for event in pending.borrow_mut().drain(..) {
        msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), event);
    }
}

fn event_summary(handler: &TypedIntoMessageSavingHandler<OrderEventAny>) -> Vec<String> {
    get_order_event_handler_messages(handler)
        .iter()
        .map(|e| format!("{:?}:{}", e.event_type(), e.client_order_id()))
        .collect()
}

fn assert_bracket_entry(cache: &Cache, status: OrderStatus, filled: &str) {
    let entry = cache.order(&ClientOrderId::from(BRACKET_ENTRY_ID)).unwrap();
    assert_eq!(entry.status(), status);
    assert_eq!(entry.filled_qty(), Quantity::from(filled));
}

fn assert_bracket_exits(
    cache: &Cache,
    handler: &TypedIntoMessageSavingHandler<OrderEventAny>,
    status: OrderStatus,
    quantity: &str,
) {
    assert_exit_quantities(cache, handler, status, [(quantity, false); 2]);
}

// Asserts the stop-loss then the take-profit exit's status, quantity and whether it is a quote
// quantity
fn assert_exit_quantities(
    cache: &Cache,
    handler: &TypedIntoMessageSavingHandler<OrderEventAny>,
    status: OrderStatus,
    expected: [(&str, bool); 2],
) {
    let summary = event_summary(handler);

    for (id, (quantity, is_quote_quantity)) in
        [BRACKET_SL_ID, BRACKET_TP_ID].into_iter().zip(expected)
    {
        let exit = cache.order(&ClientOrderId::from(id)).unwrap();
        assert_eq!(exit.status(), status, "{id}: {summary:?}");
        assert_eq!(
            exit.quantity(),
            Quantity::from(quantity),
            "{id}: {summary:?}"
        );
        assert_eq!(
            exit.is_quote_quantity(),
            is_quote_quantity,
            "{id}: {summary:?}"
        );
    }
}

#[rstest]
#[case::cancel(BracketEntryClose::Cancel, OrderStatus::Canceled)]
#[case::expire(BracketEntryClose::Expire, OrderStatus::Expired)]
#[case::modify_to_filled(BracketEntryClose::ModifyToFilled, OrderStatus::Canceled)]
fn test_close_partially_filled_oto_entry_keeps_exits_for_filled_quantity(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] close: BracketEntryClose,
    #[case] entry_status: OrderStatus,
) {
    let (mut engine, cache, handler) = submit_bracket(
        &instrument_eth_usdt,
        account_id,
        engine_config(),
        Some("4.000"),
        TimeInForce::Gtd,
        false,
    );

    close_bracket_entry(
        &mut engine,
        &instrument_eth_usdt,
        account_id,
        close,
        "4.000",
    );

    let cache = cache.borrow();
    assert_bracket_entry(&cache, entry_status, "4.000");
    assert_bracket_exits(&cache, &handler, OrderStatus::Accepted, "4.000");
}

#[rstest]
fn test_close_unfilled_oto_entry_cancels_exits(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(BracketEntryClose::Cancel, BracketEntryClose::Expire)] close: BracketEntryClose,
) {
    let (mut engine, cache, handler) = submit_bracket(
        &instrument_eth_usdt,
        account_id,
        engine_config(),
        None,
        TimeInForce::Gtd,
        false,
    );

    close_bracket_entry(
        &mut engine,
        &instrument_eth_usdt,
        account_id,
        close,
        "0.000",
    );

    assert_bracket_exits(&cache.borrow(), &handler, OrderStatus::Canceled, "10.000");
}

// Exits are released on the entry's first fill and held before it
#[rstest]
#[case::filled_price_only(Some("4.000"), None, Some("1499.00"), OrderStatus::Accepted, "10.000")]
#[case::filled_quantity_down(Some("4.000"), Some("6.000"), None, OrderStatus::Accepted, "6.000")]
#[case::filled_quantity_up(Some("4.000"), Some("12.000"), None, OrderStatus::Accepted, "12.000")]
#[case::unfilled_quantity_up(None, Some("12.000"), None, OrderStatus::Submitted, "12.000")]
fn test_modify_working_oto_entry_resizes_exits(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] filled: Option<&str>,
    #[case] quantity: Option<&str>,
    #[case] price: Option<&str>,
    #[case] exit_status: OrderStatus,
    #[case] expected: &str,
) {
    let (mut engine, cache, handler) = submit_bracket(
        &instrument_eth_usdt,
        account_id,
        engine_config(),
        filled,
        TimeInForce::Gtc,
        false,
    );

    let modify = modify_bracket_entry(&instrument_eth_usdt, quantity, price);
    engine.process_modify(&modify, account_id);

    let cache = cache.borrow();
    let entry = cache.order(&ClientOrderId::from(BRACKET_ENTRY_ID)).unwrap();
    assert!(entry.is_open());
    assert_bracket_exits(&cache, &handler, exit_status, expected);
}

// Expected (TP quantity, TP leaves, SL quantity): both exits cover what the entry can still hold
// less the quantity the TP has already sold
#[rstest]
#[case::cancel_after_exit_partial_fill(true, "1.000", Some(("4.000", "3.000", "3.000")))]
#[case::cancel_after_exit_closed_position(true, "4.000", None)]
#[case::price_modify_after_exit_partial_fill(false, "1.000", Some(("10.000", "9.000", "9.000")))]
fn test_oto_entry_sizes_exits_net_of_exit_fills(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] cancel: bool,
    #[case] tp_fill: &str,
    #[case] expected: Option<(&str, &str, &str)>,
) {
    let (mut engine, cache, handler) = submit_bracket(
        &instrument_eth_usdt,
        account_id,
        engine_config(),
        Some("4.000"),
        TimeInForce::Gtc,
        false,
    );
    let tp_id = ClientOrderId::from(BRACKET_TP_ID);
    let sl_id = ClientOrderId::from(BRACKET_SL_ID);
    add_then_remove_liquidity(
        &mut engine,
        &instrument_eth_usdt,
        OrderSide::Buy,
        "3000.00",
        tp_fill,
        2,
    );
    assert_eq!(
        cache.borrow().order(&tp_id).unwrap().filled_qty(),
        Quantity::from(tp_fill)
    );

    if cancel {
        engine.process_cancel(&cancel_bracket_entry(&instrument_eth_usdt), account_id);
    } else {
        let modify = modify_bracket_entry(&instrument_eth_usdt, None, Some("1499.00"));
        engine.process_modify(&modify, account_id);
    }

    let summary = event_summary(&handler);
    let cache = cache.borrow();
    let tp = cache.order(&tp_id).unwrap();
    let sl = cache.order(&sl_id).unwrap();

    if let Some((tp_quantity, tp_leaves, sl_quantity)) = expected {
        assert!(tp.is_open(), "{summary:?}");
        assert!(sl.is_open(), "{summary:?}");
        assert_eq!(tp.quantity(), Quantity::from(tp_quantity), "{summary:?}");
        assert_eq!(tp.leaves_qty(), Quantity::from(tp_leaves), "{summary:?}");
        assert_eq!(sl.quantity(), Quantity::from(sl_quantity), "{summary:?}");
    } else {
        assert_eq!(tp.status(), OrderStatus::Canceled, "{summary:?}");
        assert_eq!(sl.status(), OrderStatus::Canceled, "{summary:?}");
    }
}

#[rstest]
fn test_reduce_only_oto_exits_track_position_through_entry_modify_and_cancel(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let (mut engine, cache, handler) = submit_bracket(
        &instrument_eth_usdt,
        account_id,
        engine_config(),
        Some("4.000"),
        TimeInForce::Gtc,
        true,
    );
    let position_id = PositionId::new(format!(
        "{}-{}",
        instrument_eth_usdt.id(),
        StrategyId::test_default()
    ));
    let position_quantity =
        |cache: &Rc<RefCell<Cache>>| cache.borrow().position(&position_id).unwrap().quantity;
    let fill_entry = |engine: &mut CachingEngine, price: &str, size: &str, order_id: u64| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Sell,
            price,
            size,
            order_id,
        );
    };
    assert_eq!(position_quantity(&cache), Quantity::from("4.000"));

    // Fills resize the reduce-only exits to the position
    fill_entry(&mut engine, "1500.00", "3.000", 2);
    assert_eq!(position_quantity(&cache), Quantity::from("7.000"));
    assert_bracket_exits(&cache.borrow(), &handler, OrderStatus::Accepted, "7.000");

    // A price-only entry modify leaves them there
    let modify = modify_bracket_entry(&instrument_eth_usdt, None, Some("1499.00"));
    engine.process_modify(&modify, account_id);
    assert_bracket_exits(&cache.borrow(), &handler, OrderStatus::Accepted, "7.000");

    fill_entry(&mut engine, "1499.00", "1.000", 3);
    assert_eq!(position_quantity(&cache), Quantity::from("8.000"));
    assert_bracket_exits(&cache.borrow(), &handler, OrderStatus::Accepted, "8.000");

    engine.process_cancel(&cancel_bracket_entry(&instrument_eth_usdt), account_id);

    let cache = cache.borrow();
    assert_bracket_entry(&cache, OrderStatus::Canceled, "8.000");
    assert_bracket_exits(&cache, &handler, OrderStatus::Accepted, "8.000");
}

// Full trigger holds the exits for a complete fill, which a cancel or an IOC remainder rules out;
// partial trigger released them on the first fill
#[rstest]
#[case::full_cancel(true, TimeInForce::Gtc, OrderStatus::Canceled, "10.000")]
#[case::full_ioc(true, TimeInForce::Ioc, OrderStatus::Canceled, "10.000")]
#[case::partial_ioc(false, TimeInForce::Ioc, OrderStatus::Accepted, "4.000")]
fn test_partially_filled_oto_entry_closing_by_trigger_mode(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] oto_full_trigger: bool,
    #[case] time_in_force: TimeInForce,
    #[case] exit_status: OrderStatus,
    #[case] exit_quantity: &str,
) {
    let config = OrderMatchingEngineConfig {
        oto_full_trigger,
        ..engine_config()
    };
    let (mut engine, cache, handler) = submit_bracket(
        &instrument_eth_usdt,
        account_id,
        config,
        Some("4.000"),
        time_in_force,
        false,
    );

    if time_in_force != TimeInForce::Ioc {
        engine.process_cancel(&cancel_bracket_entry(&instrument_eth_usdt), account_id);
    }

    let cache = cache.borrow();
    assert_bracket_entry(&cache, OrderStatus::Canceled, "4.000");
    assert_bracket_exits(&cache, &handler, exit_status, exit_quantity);
}

#[rstest]
fn test_full_trigger_releases_exits_for_modified_entry_quantity(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let config = OrderMatchingEngineConfig {
        oto_full_trigger: true,
        ..engine_config()
    };
    let (mut engine, cache, handler) = submit_bracket(
        &instrument_eth_usdt,
        account_id,
        config,
        Some("4.000"),
        TimeInForce::Gtc,
        false,
    );
    let modify = modify_bracket_entry(&instrument_eth_usdt, Some("6.000"), None);
    engine.process_modify(&modify, account_id);
    assert!(!engine.order_exists(ClientOrderId::from(BRACKET_SL_ID)));

    // The fill that completes the reduced entry releases the exits
    let ask = book_delta(
        &instrument_eth_usdt,
        BookAction::Add,
        OrderSide::Sell,
        "1500.00",
        "2.000",
        3,
    );
    engine.process_order_book_delta(&ask).unwrap();

    let cache = cache.borrow();
    assert_bracket_entry(&cache, OrderStatus::Filled, "6.000");
    assert_bracket_exits(&cache, &handler, OrderStatus::Accepted, "6.000");
}

// Reducing the entry to its fills completes it, which is the full trigger's release condition
#[rstest]
fn test_full_trigger_entry_reduced_to_filled_releases_exits(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
    #[values(false, true)] reduce_only: bool,
) {
    let config = OrderMatchingEngineConfig {
        oto_full_trigger: true,
        ..engine_config()
    };
    let (mut engine, cache, handler) = submit_bracket(
        &instrument_eth_usdt,
        account_id,
        config,
        Some("4.000"),
        TimeInForce::Gtc,
        reduce_only,
    );
    let sl_id = ClientOrderId::from(BRACKET_SL_ID);
    assert!(!engine.order_exists(sl_id));

    run_with_dispatch(&mut engine, deferred, |engine| {
        let modify = modify_bracket_entry(&instrument_eth_usdt, Some("4.000"), None);
        engine.process_modify(&modify, account_id);
    });

    assert!(engine.order_exists(sl_id));
    assert!(engine.order_exists(ClientOrderId::from(BRACKET_TP_ID)));
    let cache = cache.borrow();
    assert_bracket_entry(&cache, OrderStatus::Canceled, "4.000");
    assert_bracket_exits(&cache, &handler, OrderStatus::Accepted, "4.000");
}

// A released exit goes through submission as on any release: a marketable TP is accepted before it
// fills, and nothing re-validates or rejects an exit the strategy never modified
#[rstest]
fn test_full_trigger_release_of_marketable_exit_follows_submission(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let config = OrderMatchingEngineConfig {
        oto_full_trigger: true,
        ..engine_config()
    };
    let (mut engine, cache, handler) = submit_bracket(
        &instrument_eth_usdt,
        account_id,
        config,
        Some("4.000"),
        TimeInForce::Gtc,
        false,
    );
    let tp_id = ClientOrderId::from(BRACKET_TP_ID);
    let bid = book_delta(
        &instrument_eth_usdt,
        BookAction::Add,
        OrderSide::Buy,
        "3100.00",
        "20.000",
        2,
    );
    engine.process_order_book_delta(&bid).unwrap();

    run_with_dispatch(&mut engine, deferred, |engine| {
        let modify = modify_bracket_entry(&instrument_eth_usdt, Some("4.000"), None);
        engine.process_modify(&modify, account_id);
    });

    let events = get_order_event_handler_messages(&handler);
    let summary = event_summary(&handler);
    let tp_events: Vec<OrderEventType> = events
        .iter()
        .filter(|event| event.client_order_id() == tp_id)
        .map(OrderEventAny::event_type)
        .collect();
    assert_eq!(
        tp_events,
        [
            OrderEventType::Updated,
            OrderEventType::Accepted,
            OrderEventType::Filled
        ],
        "{summary:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| event.event_type() == OrderEventType::ModifyRejected),
        "{summary:?}"
    );
    assert!(!engine.order_exists(tp_id));
    let cache = cache.borrow();
    let tp = cache.order(&tp_id).unwrap();
    assert_eq!(tp.status(), OrderStatus::Filled, "{summary:?}");
    assert_eq!(tp.filled_qty(), Quantity::from("4.000"), "{summary:?}");
}

#[rstest]
fn test_cancel_all_by_entry_side_keeps_exits_of_partially_filled_oto_entry(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let (mut engine, cache, handler) = submit_bracket(
        &instrument_eth_usdt,
        account_id,
        engine_config(),
        Some("4.000"),
        TimeInForce::Gtc,
        false,
    );
    let cancel_all = CancelAllOrders::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        Some(OrderSide::Buy),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    // Cancel-all selects orders by the account their submit recorded
    let order_account_id = cache
        .borrow()
        .order(&ClientOrderId::from(BRACKET_ENTRY_ID))
        .unwrap()
        .account_id()
        .unwrap();
    engine.process_cancel_all(&cancel_all, order_account_id);

    let cache = cache.borrow();
    assert_bracket_entry(&cache, OrderStatus::Canceled, "4.000");
    assert_bracket_exits(&cache, &handler, OrderStatus::Accepted, "4.000");
}

// An instrument update cancels only the orders its prices no longer fit, and the canceled entry
// leaves the exits that still fit covering its fills
#[rstest]
#[case::precision_drop(3, "0.001", "1500.005", 2, "0.01")]
#[case::tick_change(2, "0.01", "1500.03", 2, "0.05")]
fn test_instrument_update_canceling_oto_entry_keeps_fitting_exits(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] precision: u8,
    #[case] increment: &str,
    #[case] entry_price: &str,
    #[case] updated_precision: u8,
    #[case] updated_increment: &str,
) {
    let instrument =
        crypto_perpetual_with_price_precision(instrument_eth_usdt.clone(), precision, increment);
    let (mut engine, cache, handler) = bracket_engine(&instrument, engine_config());
    let orders = bracket_orders(&instrument, "10.000", entry_price, TimeInForce::Gtc, false);
    submit_orders(&mut engine, account_id, orders.to_vec());
    add_then_remove_liquidity(
        &mut engine,
        &instrument,
        OrderSide::Sell,
        entry_price,
        "4.000",
        1,
    );

    let updated = crypto_perpetual_with_price_precision(
        instrument_eth_usdt,
        updated_precision,
        updated_increment,
    );
    engine.update_instrument(updated).unwrap();

    let summary = event_summary(&handler);
    assert!(
        !summary
            .iter()
            .any(|event| event.starts_with("ModifyRejected")),
        "{summary:?}"
    );
    let cache = cache.borrow();
    assert_bracket_entry(&cache, OrderStatus::Canceled, "4.000");
    assert_bracket_exits(&cache, &handler, OrderStatus::Accepted, "4.000");
}

// A 10.000 OTO entry to buy at 1500.00 with the exits `exit_ids`
fn oto_entry(instrument: &InstrumentAny, exit_ids: Vec<ClientOrderId>) -> OrderAny {
    OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("10.000"))
        .client_order_id(ClientOrderId::from(BRACKET_ENTRY_ID))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(exit_ids)
        .submit(true)
        .build()
}

// A 10.000 OTO entry at 1500.00 whose two exits, the stop-loss then the take-profit IDs, are
// independent sell limits at `prices` with no OUO link between them
fn independent_oto_orders(
    instrument: &InstrumentAny,
    exit_quantity: &str,
    prices: [&str; 2],
) -> Vec<OrderAny> {
    let entry_id = ClientOrderId::from(BRACKET_ENTRY_ID);
    let exit_ids = [
        ClientOrderId::from(BRACKET_SL_ID),
        ClientOrderId::from(BRACKET_TP_ID),
    ];
    let entry = oto_entry(instrument, exit_ids.to_vec());
    let exits = exit_ids.iter().zip(prices).map(|(id, price)| {
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .price(Price::from(price))
            .quantity(Quantity::from(exit_quantity))
            .client_order_id(*id)
            .parent_order_id(entry_id)
            .submit(true)
            .build()
    });
    std::iter::once(entry).chain(exits).collect()
}

// Each OTO child is sized as if it covers the whole parent quantity, so two split children
// each keep covering the whole filled quantity when the parent closes
#[rstest]
fn test_split_oto_children_each_cover_whole_parent_quantity(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let (mut engine, cache, handler) = bracket_engine(&instrument_eth_usdt, engine_config());
    let orders = independent_oto_orders(&instrument_eth_usdt, "5.000", ["3000.00", "3100.00"]);
    submit_orders(&mut engine, account_id, orders);
    add_then_remove_liquidity(
        &mut engine,
        &instrument_eth_usdt,
        OrderSide::Sell,
        "1500.00",
        "4.000",
        1,
    );

    let modify = modify_bracket_entry(&instrument_eth_usdt, None, Some("1499.00"));
    engine.process_modify(&modify, account_id);
    assert_bracket_exits(&cache.borrow(), &handler, OrderStatus::Accepted, "5.000");

    engine.process_cancel(&cancel_bracket_entry(&instrument_eth_usdt), account_id);
    assert_bracket_exits(&cache.borrow(), &handler, OrderStatus::Accepted, "4.000");
}

// Under the full trigger, reducing an entry filled 4 of 10 to 4 releases its independent exits in
// turn against a 3100.00 bid. An exit that fills on release leaves the other only what it did not
// fill, whether that exit is released first or second, or both exits are marketable.
#[rstest]
#[case::marketable_first(["3000.00", "3200.00"], [OrderStatus::Filled, OrderStatus::Canceled])]
#[case::marketable_second(["3200.00", "3000.00"], [OrderStatus::Canceled, OrderStatus::Filled])]
#[case::both_marketable(["3000.00", "3050.00"], [OrderStatus::Filled, OrderStatus::Canceled])]
fn test_full_trigger_release_keeps_exits_within_entry_fills(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] prices: [&str; 2],
    #[case] statuses: [OrderStatus; 2],
    #[values(false, true)] deferred: bool,
) {
    let config = OrderMatchingEngineConfig {
        oto_full_trigger: true,
        ..engine_config()
    };
    let (mut engine, cache, handler) = bracket_engine(&instrument_eth_usdt, config);
    let orders = independent_oto_orders(&instrument_eth_usdt, "10.000", prices);
    submit_orders(&mut engine, account_id, orders);
    add_then_remove_liquidity(
        &mut engine,
        &instrument_eth_usdt,
        OrderSide::Sell,
        "1500.00",
        "4.000",
        1,
    );
    let bid = book_delta(
        &instrument_eth_usdt,
        BookAction::Add,
        OrderSide::Buy,
        "3100.00",
        "20.000",
        2,
    );
    engine.process_order_book_delta(&bid).unwrap();

    run_with_dispatch(&mut engine, deferred, |engine| {
        let modify = modify_bracket_entry(&instrument_eth_usdt, Some("4.000"), None);
        engine.process_modify(&modify, account_id);
    });

    let summary = event_summary(&handler);
    let cache = cache.borrow();
    assert_bracket_entry(&cache, OrderStatus::Canceled, "4.000");
    let mut exits_filled = Quantity::from("0.000");

    for (id, status) in [BRACKET_SL_ID, BRACKET_TP_ID].into_iter().zip(statuses) {
        let exit = cache.order(&ClientOrderId::from(id)).unwrap();
        assert_eq!(exit.status(), status, "{id}: {summary:?}");
        let canceled = format!("{:?}:{id}", OrderEventType::Canceled);
        let cancels = summary.iter().filter(|event| **event == canceled).count();
        let expected_cancels = usize::from(status == OrderStatus::Canceled);
        assert_eq!(cancels, expected_cancels, "{id}: {summary:?}");
        exits_filled = exits_filled + exit.filled_qty();
    }
    assert_eq!(exits_filled, Quantity::from("4.000"), "{summary:?}");
}

// Without the full trigger, an exit that filled 1 and then closes, ahead of the entry in the same
// deferred batch, still counts that fill, so the other exit covers the remaining 3
#[rstest]
fn test_deferred_exit_fill_and_close_before_entry_cancel_counts_exit_fill(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(OrderStatus::Canceled, OrderStatus::Expired)] exit_status: OrderStatus,
) {
    let (mut engine, cache, handler) = bracket_engine(&instrument_eth_usdt, engine_config());
    let mut orders = independent_oto_orders(&instrument_eth_usdt, "10.000", ["3000.00", "3100.00"]);
    let sl_id = ClientOrderId::from(BRACKET_SL_ID);

    if exit_status == OrderStatus::Expired {
        orders[1] = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_eth_usdt.id())
            .side(OrderSide::Sell)
            .price(Price::from("3000.00"))
            .quantity(Quantity::from("10.000"))
            .time_in_force(TimeInForce::Gtd)
            .expire_time(UnixNanos::from(BRACKET_EXPIRE_NS))
            .client_order_id(sl_id)
            .parent_order_id(ClientOrderId::from(BRACKET_ENTRY_ID))
            .submit(true)
            .build();
    }
    submit_orders(&mut engine, account_id, orders);
    add_then_remove_liquidity(
        &mut engine,
        &instrument_eth_usdt,
        OrderSide::Sell,
        "1500.00",
        "4.000",
        1,
    );
    let cancel_sl = CancelOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        sl_id,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    run_with_dispatch(&mut engine, true, |engine| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Buy,
            "3000.00",
            "1.000",
            2,
        );

        if exit_status == OrderStatus::Expired {
            let ts = UnixNanos::from(BRACKET_EXPIRE_NS + 1);
            engine.process_quote_tick(&QuoteTick::new(
                instrument_eth_usdt.id(),
                Price::from("1490.00"),
                Price::from("1510.00"),
                Quantity::from("1.000"),
                Quantity::from("1.000"),
                ts,
                ts,
            ));
        } else {
            engine.process_cancel(&cancel_sl, account_id);
        }
        engine.process_cancel(&cancel_bracket_entry(&instrument_eth_usdt), account_id);
    });

    let summary = event_summary(&handler);
    let cache = cache.borrow();
    assert_bracket_entry(&cache, OrderStatus::Canceled, "4.000");
    let sl = cache.order(&sl_id).unwrap();
    assert_eq!(sl.status(), exit_status, "{summary:?}");
    assert_eq!(sl.filled_qty(), Quantity::from("1.000"), "{summary:?}");
    let tp = cache.order(&ClientOrderId::from(BRACKET_TP_ID)).unwrap();
    assert_eq!(tp.status(), OrderStatus::Accepted, "{summary:?}");
    assert_eq!(tp.quantity(), Quantity::from("3.000"), "{summary:?}");
}

#[rstest]
fn test_marketable_modify_of_oto_entry_keeps_exits(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let (mut engine, cache, handler) = bracket_engine(&instrument_eth_usdt, engine_config());
    let ask = book_delta(
        &instrument_eth_usdt,
        BookAction::Add,
        OrderSide::Sell,
        "1500.00",
        "10.000",
        1,
    );
    engine.process_order_book_delta(&ask).unwrap();
    let orders = bracket_orders(
        &instrument_eth_usdt,
        "1.000",
        "1490.00",
        TimeInForce::Gtc,
        false,
    );
    submit_orders(&mut engine, account_id, orders.to_vec());

    // A price modify that crosses the ask fills the whole entry
    run_with_dispatch(&mut engine, deferred, |engine| {
        let modify = modify_bracket_entry(&instrument_eth_usdt, None, Some("1505.00"));
        engine.process_modify(&modify, account_id);
    });

    let cache = cache.borrow();
    assert_bracket_entry(&cache, OrderStatus::Filled, "1.000");
    assert_bracket_exits(&cache, &handler, OrderStatus::Accepted, "1.000");
}

#[rstest]
fn test_deferred_close_sizes_oto_exits_from_engine_fills(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(BracketEntryClose::Cancel, BracketEntryClose::Expire)] close: BracketEntryClose,
) {
    let (mut engine, cache, handler) = submit_bracket(
        &instrument_eth_usdt,
        account_id,
        engine_config(),
        Some("4.000"),
        TimeInForce::Gtd,
        false,
    );

    // A further fill the cache has not applied yet when the entry closes
    run_with_dispatch(&mut engine, true, |engine| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Sell,
            "1500.00",
            "2.000",
            3,
        );
        close_bracket_entry(engine, &instrument_eth_usdt, account_id, close, "6.000");
    });

    let cache = cache.borrow();
    let entry = cache.order(&ClientOrderId::from(BRACKET_ENTRY_ID)).unwrap();
    assert!(entry.is_closed());
    assert_eq!(entry.filled_qty(), Quantity::from("6.000"));
    assert_bracket_exits(&cache, &handler, OrderStatus::Accepted, "6.000");
}

#[rstest]
fn test_deferred_fill_then_cancel_keeps_released_oto_exits(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
) {
    let (mut engine, cache, handler) = submit_bracket(
        &instrument_eth_usdt,
        account_id,
        engine_config(),
        None,
        TimeInForce::Gtc,
        false,
    );

    // The fill releases the exits into the book before the cache sees their acceptance
    run_with_dispatch(&mut engine, true, |engine| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Sell,
            "1500.00",
            "4.000",
            2,
        );
        assert!(engine.order_exists(ClientOrderId::from(BRACKET_SL_ID)));
        engine.process_cancel(&cancel_bracket_entry(&instrument_eth_usdt), account_id);
    });

    let cache = cache.borrow();
    assert_bracket_entry(&cache, OrderStatus::Canceled, "4.000");
    assert_bracket_exits(&cache, &handler, OrderStatus::Accepted, "4.000");
}

#[rstest]
#[case::reduce_to_filled(Some("4.000"), None, true, "4.000")]
#[case::complete_by_price_modify(None, Some("1505.00"), true, "10.000")]
#[case::reduce_working(Some("6.000"), None, false, "4.000")]
#[case::increase_working(Some("12.000"), None, false, "4.000")]
fn test_deferred_exit_cancel_then_entry_modify_leaves_exits_canceled(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] quantity: Option<&str>,
    #[case] price: Option<&str>,
    #[case] entry_closed: bool,
    #[case] entry_filled: &str,
) {
    let (mut engine, cache, handler) = submit_bracket(
        &instrument_eth_usdt,
        account_id,
        engine_config(),
        Some("4.000"),
        TimeInForce::Gtc,
        false,
    );
    let ask = book_delta(
        &instrument_eth_usdt,
        BookAction::Add,
        OrderSide::Sell,
        "1502.00",
        "6.000",
        2,
    );
    engine.process_order_book_delta(&ask).unwrap();
    let tp_id = ClientOrderId::from(BRACKET_TP_ID);
    let cancel_tp = CancelOrder::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument_eth_usdt.id(),
        tp_id,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    // The strategy cancels the take-profit, which cancels its OUO stop-loss, and modifies the
    // entry before any of those events are applied
    run_with_dispatch(&mut engine, true, |engine| {
        engine.process_cancel(&cancel_tp, account_id);
        let modify = modify_bracket_entry(&instrument_eth_usdt, quantity, price);
        engine.process_modify(&modify, account_id);

        for id in [BRACKET_SL_ID, BRACKET_TP_ID] {
            assert!(!engine.order_exists(ClientOrderId::from(id)), "{id}");
        }
    });

    let cache = cache.borrow();
    let entry = cache.order(&ClientOrderId::from(BRACKET_ENTRY_ID)).unwrap();
    assert_eq!(entry.is_closed(), entry_closed);
    assert_eq!(entry.filled_qty(), Quantity::from(entry_filled));
    let summary = event_summary(&handler);

    for id in [BRACKET_SL_ID, BRACKET_TP_ID] {
        let count = |event_type: OrderEventType| {
            let event = format!("{event_type:?}:{id}");
            summary.iter().filter(|e| **e == event).count()
        };
        assert_eq!(count(OrderEventType::Canceled), 1, "{id}: {summary:?}");
        assert_eq!(count(OrderEventType::Updated), 0, "{id}: {summary:?}");
        let exit = cache.order(&ClientOrderId::from(id)).unwrap();
        assert_eq!(exit.status(), OrderStatus::Canceled, "{id}: {summary:?}");
    }
}

// A held exit canceled in the same deferred callback as the release stays canceled
#[rstest]
#[case::full_reduce_to_filled(
    true,
    Some("4.000"),
    Some((Some("4.000"), None)),
    OrderStatus::Canceled,
    "4.000"
)]
#[case::full_complete_by_price_modify(
    true,
    Some("4.000"),
    Some((None, Some("1505.00"))),
    OrderStatus::Filled,
    "10.000"
)]
#[case::partial_first_fill_by_price_modify(
    false,
    None,
    Some((None, Some("1505.00"))),
    OrderStatus::PartiallyFilled,
    "6.000"
)]
#[case::partial_first_fill_by_book(false, None, None, OrderStatus::PartiallyFilled, "6.000")]
fn test_deferred_held_exit_cancel_then_release_leaves_exits_canceled(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] oto_full_trigger: bool,
    #[case] filled: Option<&str>,
    #[case] modify: Option<(Option<&str>, Option<&str>)>,
    #[case] entry_status: OrderStatus,
    #[case] entry_filled: &str,
) {
    let config = OrderMatchingEngineConfig {
        oto_full_trigger,
        ..engine_config()
    };

    let (mut engine, cache, handler) = submit_bracket(
        &instrument_eth_usdt,
        account_id,
        config,
        filled,
        TimeInForce::Gtc,
        false,
    );
    let ask = book_delta(
        &instrument_eth_usdt,
        BookAction::Add,
        OrderSide::Sell,
        "1502.00",
        "6.000",
        2,
    );
    engine.process_order_book_delta(&ask).unwrap();

    run_with_dispatch(&mut engine, true, |engine| {
        let cancel_tp = cancel_bracket_order(&instrument_eth_usdt, BRACKET_TP_ID);
        engine.process_cancel(&cancel_tp, account_id);

        if let Some((quantity, price)) = modify {
            let modify = modify_bracket_entry(&instrument_eth_usdt, quantity, price);
            engine.process_modify(&modify, account_id);
        } else {
            let ask = book_delta(
                &instrument_eth_usdt,
                BookAction::Add,
                OrderSide::Sell,
                "1500.00",
                "6.000",
                3,
            );
            engine.process_order_book_delta(&ask).unwrap();
        }
    });

    let cache = cache.borrow();
    assert_bracket_entry(&cache, entry_status, entry_filled);
    let summary = event_summary(&handler);

    for id in [BRACKET_SL_ID, BRACKET_TP_ID] {
        let count = |event_type: OrderEventType| {
            let event = format!("{event_type:?}:{id}");
            summary.iter().filter(|e| **e == event).count()
        };

        assert!(!engine.order_exists(ClientOrderId::from(id)), "{id}");
        assert_eq!(count(OrderEventType::Canceled), 1, "{id}: {summary:?}");
        assert_eq!(count(OrderEventType::Accepted), 0, "{id}: {summary:?}");
        assert_eq!(count(OrderEventType::Updated), 0, "{id}: {summary:?}");
        let exit = cache.order(&ClientOrderId::from(id)).unwrap();
        assert_eq!(exit.status(), OrderStatus::Canceled, "{id}: {summary:?}");
    }
}

// An OTO entry to buy at 1500.00, submitted as the quote quantity 15000.000, with a STOP_MARKET
// exit triggering at 100.00 and a LIMIT exit at 3000.00 holding the quote quantities `notionals`.
// `bracket` links the exits OUO and makes them reduce-only, as `OrderFactory.bracket` does.
fn quote_quantity_oto_orders(
    instrument: &InstrumentAny,
    notionals: [&str; 2],
    bracket: bool,
) -> Vec<OrderAny> {
    let entry_id = ClientOrderId::from(BRACKET_ENTRY_ID);
    let sl_id = ClientOrderId::from(BRACKET_SL_ID);
    let tp_id = ClientOrderId::from(BRACKET_TP_ID);
    let entry = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("15000.000"))
        .quote_quantity(true)
        .client_order_id(entry_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![sl_id, tp_id])
        .submit(true)
        .build();
    let mut sl = OrderTestBuilder::new(OrderType::StopMarket);
    sl.trigger_price(Price::from("100.00"));
    let mut tp = OrderTestBuilder::new(OrderType::Limit);
    tp.price(Price::from("3000.00"));
    let exits = [(sl, sl_id, tp_id), (tp, tp_id, sl_id)];
    let exits = exits
        .into_iter()
        .zip(notionals)
        .map(|((mut exit, id, sibling_id), notional)| {
            exit.instrument_id(instrument.id())
                .side(OrderSide::Sell)
                .quantity(Quantity::from(notional))
                .quote_quantity(true)
                .reduce_only(bracket)
                .client_order_id(id)
                .parent_order_id(entry_id)
                .submit(true);

            if bracket {
                exit.contingency_type(ContingencyType::Ouo)
                    .linked_order_ids(vec![sibling_id]);
            }
            exit.build()
        });
    std::iter::once(entry).chain(exits).collect()
}

// Reducing the entry to its fills releases the held exits sized in base, so their submission does
// not convert again. The resting 500.00 bid is not a price either exit converts at.
#[rstest]
#[case::covering(["1000.000", "30000.000"], [("4.000", false), ("4.000", false)])]
#[case::smaller(["300.000", "6000.000"], [("3.000", false), ("2.000", false)])]
fn test_full_trigger_release_sizes_quote_quantity_exits(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] notionals: [&str; 2],
    #[case] expected: [(&str, bool); 2],
    #[values(false, true)] bracket: bool,
    #[values(false, true)] deferred: bool,
) {
    let config = OrderMatchingEngineConfig {
        oto_full_trigger: true,
        ..engine_config()
    };
    let (mut engine, cache, handler) = bracket_engine(&instrument_eth_usdt, config);
    let orders = quote_quantity_oto_orders(&instrument_eth_usdt, notionals, bracket);
    submit_orders(&mut engine, account_id, orders);
    add_then_remove_liquidity(
        &mut engine,
        &instrument_eth_usdt,
        OrderSide::Sell,
        "1500.00",
        "4.000",
        1,
    );
    let bid = book_delta(
        &instrument_eth_usdt,
        BookAction::Add,
        OrderSide::Buy,
        "500.00",
        "20.000",
        2,
    );
    engine.process_order_book_delta(&bid).unwrap();

    run_with_dispatch(&mut engine, deferred, |engine| {
        let modify = modify_bracket_entry(&instrument_eth_usdt, Some("4.000"), None);
        engine.process_modify(&modify, account_id);
    });

    for id in [BRACKET_SL_ID, BRACKET_TP_ID] {
        assert!(engine.order_exists(ClientOrderId::from(id)), "{id}");
    }
    let cache = cache.borrow();
    assert_bracket_entry(&cache, OrderStatus::Canceled, "4.000");
    assert_exit_quantities(&cache, &handler, OrderStatus::Accepted, expected);
}

// The stop rests with its quote quantity until it triggers. Canceling the entry leaves it in base,
// so a bid gapping to 50.00 fills no more than that. An inverse instrument converts nothing.
#[rstest]
#[case::covering(false, "1000.000", [("4.000", false), ("4.000", false)], "4.000")]
#[case::smaller(false, "300.000", [("3.000", false), ("4.000", false)], "3.000")]
#[case::inverse(true, "1000.000", [("4.000", true), ("4.000", true)], "4.000")]
fn test_close_oto_entry_sizes_resting_quote_quantity_stop(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    account_id: AccountId,
    #[case] is_inverse: bool,
    #[case] sl_notional: &str,
    #[case] expected: [(&str, bool); 2],
    #[case] sl_filled: &str,
    #[values(false, true)] deferred: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(CryptoPerpetual {
        is_inverse,
        ..crypto_perpetual_ethusdt
    });
    let (mut engine, cache, handler) = bracket_engine(&instrument, engine_config());
    let orders = quote_quantity_oto_orders(&instrument, [sl_notional, "30000.000"], false);
    submit_orders(&mut engine, account_id, orders);
    add_then_remove_liquidity(
        &mut engine,
        &instrument,
        OrderSide::Sell,
        "1500.00",
        "4.000",
        1,
    );
    let sl_id = ClientOrderId::from(BRACKET_SL_ID);
    assert!(cache.borrow().order(&sl_id).unwrap().is_quote_quantity());

    run_with_dispatch(&mut engine, deferred, |engine| {
        engine.process_cancel(&cancel_bracket_entry(&instrument), account_id);
    });

    assert_bracket_entry(&cache.borrow(), OrderStatus::Canceled, "4.000");
    assert_exit_quantities(&cache.borrow(), &handler, OrderStatus::Accepted, expected);

    run_with_dispatch(&mut engine, deferred, |engine| {
        let bid = book_delta(
            &instrument,
            BookAction::Add,
            OrderSide::Buy,
            "50.00",
            "20.000",
            2,
        );
        engine.process_order_book_delta(&bid).unwrap();
    });

    let cache = cache.borrow();
    let sl = cache.order(&sl_id).unwrap();
    let summary = event_summary(&handler);
    assert_eq!(sl.status(), OrderStatus::Filled, "{summary:?}");
    assert_eq!(sl.filled_qty(), Quantity::from(sl_filled), "{summary:?}");
}

// Reduce-only resizing gives a quote quantity stop a base quantity, except on inverse instruments
#[rstest]
#[case::linear(false, "1000.000", true)]
#[case::linear_matching_target(false, "6.000", true)]
#[case::linear_resized_by_ouo_sibling(false, "1000.000", false)]
#[case::inverse(true, "1000.000", true)]
fn test_reduce_only_resize_gives_quote_quantity_exits_base_quantity(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    account_id: AccountId,
    #[case] is_inverse: bool,
    #[case] sl_notional: &str,
    #[case] sl_reduce_only: bool,
    #[values(false, true)] deferred: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(CryptoPerpetual {
        is_inverse,
        ..crypto_perpetual_ethusdt
    });

    let (mut engine, cache, handler) = bracket_engine(&instrument, engine_config());
    let mut orders = quote_quantity_oto_orders(&instrument, [sl_notional, "30000.000"], true);

    if !sl_reduce_only {
        orders[1] = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .trigger_price(Price::from("100.00"))
            .quantity(Quantity::from(sl_notional))
            .quote_quantity(true)
            .client_order_id(ClientOrderId::from(BRACKET_SL_ID))
            .parent_order_id(ClientOrderId::from(BRACKET_ENTRY_ID))
            .contingency_type(ContingencyType::Ouo)
            .linked_order_ids(vec![ClientOrderId::from(BRACKET_TP_ID)])
            .submit(true)
            .build();
    }

    submit_orders(&mut engine, account_id, orders);

    // Resizing needs an open position, which the first fill opens
    for (size, order_id) in [("4.000", 1), ("2.000", 2)] {
        add_then_remove_liquidity(
            &mut engine,
            &instrument,
            OrderSide::Sell,
            "1500.00",
            size,
            order_id,
        );
    }

    let expected = [("6.000", is_inverse); 2];
    assert_exit_quantities(&cache.borrow(), &handler, OrderStatus::Accepted, expected);

    run_with_dispatch(&mut engine, deferred, |engine| {
        engine.process_cancel(&cancel_bracket_entry(&instrument), account_id);
    });

    assert_bracket_entry(&cache.borrow(), OrderStatus::Canceled, "6.000");
    assert_exit_quantities(&cache.borrow(), &handler, OrderStatus::Accepted, expected);

    run_with_dispatch(&mut engine, deferred, |engine| {
        let bid = book_delta(
            &instrument,
            BookAction::Add,
            OrderSide::Buy,
            "50.00",
            "20.000",
            3,
        );
        engine.process_order_book_delta(&bid).unwrap();
    });

    let cache = cache.borrow();
    let sl = cache.order(&ClientOrderId::from(BRACKET_SL_ID)).unwrap();
    let summary = event_summary(&handler);
    assert_eq!(sl.status(), OrderStatus::Filled, "{summary:?}");
    assert_eq!(sl.filled_qty(), Quantity::from("6.000"), "{summary:?}");
}

#[rstest]
fn test_deferred_reduce_only_resize_keeps_quote_stop_in_base(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] cancel_entry: bool,
) {
    let (mut engine, cache, handler) = bracket_engine(&instrument_eth_usdt, engine_config());
    let orders = quote_quantity_oto_orders(&instrument_eth_usdt, ["1000.000", "30000.000"], true);
    submit_orders(&mut engine, account_id, orders);
    let sl_id = ClientOrderId::from(BRACKET_SL_ID);

    run_with_dispatch(&mut engine, true, |engine| {
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Sell,
            "1500.00",
            "6.000",
            1,
        );

        // The resize is queued while the cache still holds the original quote quantity
        {
            let cache = cache.borrow();
            let sl = cache.order(&sl_id).unwrap();
            assert_eq!(sl.quantity(), Quantity::from("1000.000"));
            assert!(sl.is_quote_quantity());
        }

        if cancel_entry {
            engine.process_cancel(&cancel_bracket_entry(&instrument_eth_usdt), account_id);
        }

        let bid = book_delta(
            &instrument_eth_usdt,
            BookAction::Add,
            OrderSide::Buy,
            "50.00",
            "20.000",
            2,
        );
        engine.process_order_book_delta(&bid).unwrap();
    });

    let events = get_order_event_handler_messages(&handler);

    let updates: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Updated(update) if update.client_order_id == sl_id => {
                Some((update.quantity, update.is_quote_quantity))
            }
            _ => None,
        })
        .collect();

    let fills: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.client_order_id == sl_id => {
                Some((fill.last_qty, fill.last_px))
            }
            _ => None,
        })
        .collect();

    assert_eq!(updates, vec![(Quantity::from("6.000"), false)]);
    assert_eq!(fills, vec![(Quantity::from("6.000"), Price::from("50.00"))]);

    if cancel_entry {
        let resize = events
            .iter()
            .position(|event| {
                event.client_order_id() == sl_id && event.event_type() == OrderEventType::Updated
            })
            .unwrap();

        let cancel = events
            .iter()
            .position(|event| {
                event.client_order_id() == ClientOrderId::from(BRACKET_ENTRY_ID)
                    && event.event_type() == OrderEventType::Canceled
            })
            .unwrap();

        assert!(resize < cancel);
    }

    let cache = cache.borrow();
    let sl = cache.order(&sl_id).unwrap();
    assert_eq!(sl.status(), OrderStatus::Filled);
    assert_eq!(sl.quantity(), Quantity::from("6.000"));
    assert_eq!(sl.filled_qty(), Quantity::from("6.000"));
    assert_eq!(sl.leaves_qty(), Quantity::from("0.000"));
    assert!(!sl.is_quote_quantity());

    if cancel_entry {
        assert_bracket_entry(&cache, OrderStatus::Canceled, "6.000");
    }
}

// The limit exit's conversion, and the entry's own when it is submitted in the batch, have not
// reached the cache when the cancel sizes the exits. The entry converts once.
#[rstest]
fn test_deferred_fill_then_cancel_sizes_quote_quantity_exits(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] submitted_in_batch: bool,
) {
    let (mut engine, cache, handler) = bracket_engine(&instrument_eth_usdt, engine_config());
    let orders = quote_quantity_oto_orders(&instrument_eth_usdt, ["1000.000", "30000.000"], false);

    if !submitted_in_batch {
        submit_orders(&mut engine, account_id, orders.clone());
    }

    run_with_dispatch(&mut engine, true, |engine| {
        if submitted_in_batch {
            submit_orders(engine, account_id, orders);
        }
        add_then_remove_liquidity(
            engine,
            &instrument_eth_usdt,
            OrderSide::Sell,
            "1500.00",
            "4.000",
            1,
        );
        engine.process_cancel(&cancel_bracket_entry(&instrument_eth_usdt), account_id);
    });

    let summary = event_summary(&handler);
    let entry_updated = format!("{:?}:{BRACKET_ENTRY_ID}", OrderEventType::Updated);
    let entry_updates = summary.iter().filter(|e| **e == entry_updated).count();
    assert_eq!(entry_updates, 1, "{summary:?}");
    let cache = cache.borrow();
    assert_bracket_entry(&cache, OrderStatus::Canceled, "4.000");
    assert_exit_quantities(
        &cache,
        &handler,
        OrderStatus::Accepted,
        [("4.000", false), ("4.000", false)],
    );
}

// Before the entry fills its exits are held with their quote quantities. A modify that changes
// what they cover sizes them in base, and one that does not leaves them as they are.
#[rstest]
#[case::reduce(Some("6.000"), None, [("6.000", false), ("6.000", false)])]
#[case::increase(Some("12.000"), None, [("12.000", false), ("12.000", false)])]
#[case::price_only(None, Some("1499.00"), [("1000.000", true), ("30000.000", true)])]
fn test_modify_unfilled_oto_entry_sizes_quote_quantity_exits(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] quantity: Option<&str>,
    #[case] price: Option<&str>,
    #[case] expected: [(&str, bool); 2],
    #[values(false, true)] oto_full_trigger: bool,
) {
    let config = OrderMatchingEngineConfig {
        oto_full_trigger,
        ..engine_config()
    };
    let (mut engine, cache, handler) = bracket_engine(&instrument_eth_usdt, config);
    let orders = quote_quantity_oto_orders(&instrument_eth_usdt, ["1000.000", "30000.000"], false);
    submit_orders(&mut engine, account_id, orders);

    let modify = modify_bracket_entry(&instrument_eth_usdt, quantity, price);
    engine.process_modify(&modify, account_id);

    assert_exit_quantities(&cache.borrow(), &handler, OrderStatus::Submitted, expected);
}

// A STOP_MARKET entry holds its quote quantity until it fills, so a modify gives its quantity in
// quote. Exits holding quote quantities follow it, and exits in base are left as they are.
#[rstest]
#[case::quote_exits(true, "20000.000", ("30000.000", true))]
#[case::base_exits(false, "10.000", ("10.000", false))]
fn test_modify_oto_entry_holding_quote_quantity_sizes_only_quote_quantity_exits(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] quote_exits: bool,
    #[case] exit_quantity: &str,
    #[case] expected: (&str, bool),
) {
    let (mut engine, cache, handler) = bracket_engine(&instrument_eth_usdt, engine_config());
    let entry_id = ClientOrderId::from(BRACKET_ENTRY_ID);
    let exit_ids = [
        ClientOrderId::from(BRACKET_SL_ID),
        ClientOrderId::from(BRACKET_TP_ID),
    ];
    let entry = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("2000.00"))
        .quantity(Quantity::from("20000.000"))
        .quote_quantity(true)
        .client_order_id(entry_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(exit_ids.to_vec())
        .submit(true)
        .build();
    let exits = exit_ids
        .iter()
        .zip(["3000.00", "3100.00"])
        .map(|(id, price)| {
            OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument_eth_usdt.id())
                .side(OrderSide::Sell)
                .price(Price::from(price))
                .quantity(Quantity::from(exit_quantity))
                .quote_quantity(quote_exits)
                .client_order_id(*id)
                .parent_order_id(entry_id)
                .submit(true)
                .build()
        });
    let orders = std::iter::once(entry).chain(exits).collect();
    submit_orders(&mut engine, account_id, orders);
    assert!(cache.borrow().order(&entry_id).unwrap().is_quote_quantity());

    let modify = modify_bracket_entry(&instrument_eth_usdt, Some("30000.000"), None);
    engine.process_modify(&modify, account_id);

    let cache = cache.borrow();
    let entry = cache.order(&entry_id).unwrap();
    assert_eq!(entry.quantity(), Quantity::from("30000.000"));
    assert_exit_quantities(&cache, &handler, OrderStatus::Submitted, [expected; 2]);
}

// A held exit is sized in base at the price its submission converts at: a MARKET exit at the
// opposing best (without one it is not sized and its submission rejects it), and a STOP_LIMIT exit
// at its 80.00 limit price, where its 360.000 is worth 4.500, not at its 100.00 trigger price.
#[rstest]
#[case::market_sell_at_the_bid(
    (OrderType::Market, OrderSide::Sell),
    true,
    &[OrderEventType::Updated, OrderEventType::Filled],
    ("4.000", "4.000")
)]
#[case::market_buy_at_the_ask(
    (OrderType::Market, OrderSide::Buy),
    true,
    &[OrderEventType::Updated, OrderEventType::Filled],
    ("4.000", "4.000")
)]
#[case::market_without_a_bid(
    (OrderType::Market, OrderSide::Sell),
    false,
    &[OrderEventType::Rejected],
    ("31000.000", "0.000")
)]
#[case::stop_limit(
    (OrderType::StopLimit, OrderSide::Sell),
    false,
    &[OrderEventType::Updated, OrderEventType::Accepted],
    ("4.000", "0.000")
)]
fn test_full_trigger_release_sizes_quote_quantity_exit_at_its_conversion_price(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] exit_type_and_side: (OrderType, OrderSide),
    #[case] with_opposing_best: bool,
    #[case] exit_events: &[OrderEventType],
    #[case] exit_quantity_and_filled: (&str, &str),
    #[values(false, true)] deferred: bool,
) {
    let config = OrderMatchingEngineConfig {
        oto_full_trigger: true,
        ..engine_config()
    };
    let (mut engine, cache, handler) = bracket_engine(&instrument_eth_usdt, config);
    let (exit_type, exit_side) = exit_type_and_side;
    let exit_id = ClientOrderId::from(BRACKET_TP_ID);
    let entry = oto_entry(&instrument_eth_usdt, vec![exit_id]);
    let mut exit = OrderTestBuilder::new(exit_type);
    exit.instrument_id(instrument_eth_usdt.id())
        .side(exit_side)
        .quantity(Quantity::from("31000.000"))
        .quote_quantity(true)
        .client_order_id(exit_id)
        .parent_order_id(entry.client_order_id())
        .submit(true);

    if exit_type == OrderType::StopLimit {
        exit.quantity(Quantity::from("360.000"))
            .trigger_price(Price::from("100.00"))
            .price(Price::from("80.00"));
    }
    submit_orders(&mut engine, account_id, vec![entry, exit.build()]);
    add_then_remove_liquidity(
        &mut engine,
        &instrument_eth_usdt,
        OrderSide::Sell,
        "1500.00",
        "4.000",
        1,
    );

    if with_opposing_best {
        let best = book_delta(
            &instrument_eth_usdt,
            BookAction::Add,
            exit_side.opposite(),
            "3100.00",
            "20.000",
            2,
        );
        engine.process_order_book_delta(&best).unwrap();
    }

    run_with_dispatch(&mut engine, deferred, |engine| {
        let modify = modify_bracket_entry(&instrument_eth_usdt, Some("4.000"), None);
        engine.process_modify(&modify, account_id);
    });

    let summary = event_summary(&handler);
    let events: Vec<OrderEventType> = get_order_event_handler_messages(&handler)
        .iter()
        .filter(|event| event.client_order_id() == exit_id)
        .map(OrderEventAny::event_type)
        .collect();
    assert_eq!(events, exit_events, "{summary:?}");
    let (exit_quantity, exit_filled) = exit_quantity_and_filled;
    let cache = cache.borrow();
    let exit = cache.order(&exit_id).unwrap();
    assert_eq!(
        exit.quantity(),
        Quantity::from(exit_quantity),
        "{summary:?}"
    );
    assert_eq!(
        exit.filled_qty(),
        Quantity::from(exit_filled),
        "{summary:?}"
    );
}

// The entry's instrument under another symbol, which the venue gives its own matching engine
fn other_instrument(crypto_perpetual_ethusdt: CryptoPerpetual) -> InstrumentAny {
    InstrumentAny::CryptoPerpetual(CryptoPerpetual {
        id: InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        raw_symbol: Symbol::from("BTCUSDT"),
        ..crypto_perpetual_ethusdt
    })
}

// A sell exit for 10.000 on `other`: a LIMIT at 3000.00, or a STOP_MARKET triggering at 100.00
fn exit_on_another_instrument(other: &InstrumentAny, order_type: OrderType) -> OrderTestBuilder {
    let mut exit = OrderTestBuilder::new(order_type);
    exit.instrument_id(other.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("10.000"))
        .client_order_id(ClientOrderId::from(BRACKET_TP_ID))
        .parent_order_id(ClientOrderId::from(BRACKET_ENTRY_ID));

    if order_type == OrderType::StopMarket {
        exit.trigger_price(Price::from("100.00"));
    } else {
        exit.price(Price::from("3000.00"));
    }
    exit
}

// A 10.000 OTO entry at 1500.00 on `instrument` with `exit` on `other`, cached as initialized, and
// the engine matching `other` on the same cache
fn submit_entry_with_exit_on_another_instrument(
    instrument: &InstrumentAny,
    other: &InstrumentAny,
    account_id: AccountId,
    config: OrderMatchingEngineConfig,
    exit: &OrderAny,
) -> (
    CachingEngine,
    CachingEngine,
    Rc<RefCell<Cache>>,
    TypedIntoMessageSavingHandler<OrderEventAny>,
    MatchingOrders,
) {
    let (mut engine, cache, handler) = bracket_engine(instrument, config.clone());
    cache.borrow_mut().add_instrument(other.clone()).unwrap();

    let mut other_engine = CachingEngine {
        engine: OrderMatchingEngine::new(
            other.clone(),
            2,
            FillModelHandle::default(),
            FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
            BookType::L2_MBP,
            OmsType::Netting,
            AccountType::Cash,
            Rc::new(RefCell::new(VirtualClock::new())),
            cache.clone(),
            config,
        ),
        cache: cache.clone(),
    };

    let matching_orders = MatchingOrders::default();
    engine.set_matching_orders(matching_orders.clone());
    other_engine.set_matching_orders(matching_orders.clone());
    let mut entry = oto_entry(instrument, vec![exit.client_order_id()]);
    cache_order(&cache, exit);
    engine.process_order(&mut entry, account_id);
    (engine, other_engine, cache, handler, matching_orders)
}

// Submits the cached exit to the engine matching its instrument, as the venue routes it. Its
// submitted event reaches the cache first, or is queued on `deferred` with the engine's events.
fn submit_exit_on_another_instrument(
    other_engine: &mut CachingEngine,
    cache: &Rc<RefCell<Cache>>,
    account_id: AccountId,
    deferred: Option<&RefCell<Vec<OrderEventAny>>>,
) {
    let exit_id = ClientOrderId::from(BRACKET_TP_ID);
    let exit = cache.borrow().order(&exit_id).unwrap().clone();
    let submitted = TestOrderEventStubs::submitted(&exit, account_id);

    if let Some(pending) = deferred {
        pending.borrow_mut().push(submitted);
    } else {
        cache.borrow_mut().update_order(&submitted).unwrap();
    }
    let mut exit = cache.borrow().order(&exit_id).unwrap().clone();
    other_engine.process_order(&mut exit, account_id);
}

fn count_exit_events(
    handler: &TypedIntoMessageSavingHandler<OrderEventAny>,
    event_type: &OrderEventType,
) -> usize {
    let event = format!("{event_type:?}:{BRACKET_TP_ID}");
    event_summary(handler)
        .iter()
        .filter(|e| **e == event)
        .count()
}

// The exit's own engine matches it whether submission or a parent fill releases it
#[rstest]
#[case::submitted_after_fill_cancel(OrderType::Limit, false, None, "4.000")]
#[case::submitted_after_fill_reduce(OrderType::Limit, false, Some("6.000"), "6.000")]
#[case::released_by_fill_cancel(OrderType::Limit, true, None, "4.000")]
#[case::quote_quantity_stop_cancel(OrderType::StopMarket, false, None, "4.000")]
fn test_oto_entry_sizes_exit_working_on_another_instrument(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    account_id: AccountId,
    #[case] exit_type: OrderType,
    #[case] submitted_before_fill: bool,
    #[case] reduce_to: Option<&str>,
    #[case] exit_quantity: &str,
    #[values(false, true)] deferred: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let other = other_instrument(crypto_perpetual_ethusdt);
    let mut exit = exit_on_another_instrument(&other, exit_type);

    if exit_type == OrderType::StopMarket {
        exit.quantity(Quantity::from("1000.000"))
            .quote_quantity(true);
    }

    let (mut engine, mut other_engine, cache, handler, matching_orders) =
        submit_entry_with_exit_on_another_instrument(
            &instrument,
            &other,
            account_id,
            engine_config(),
            &exit.build(),
        );
    let exit_id = ClientOrderId::from(BRACKET_TP_ID);

    if submitted_before_fill {
        submit_exit_on_another_instrument(&mut other_engine, &cache, account_id, None);
    }
    add_then_remove_liquidity(
        &mut engine,
        &instrument,
        OrderSide::Sell,
        "1500.00",
        "4.000",
        1,
    );
    route_oto_releases(&matching_orders, &mut engine, &mut other_engine);
    if !submitted_before_fill {
        submit_exit_on_another_instrument(&mut other_engine, &cache, account_id, None);
    }

    assert!(!engine.order_exists(exit_id));
    assert!(other_engine.order_exists(exit_id));

    run_with_dispatch(&mut engine, deferred, |engine| {
        match reduce_to {
            Some(quantity) => {
                let modify = modify_bracket_entry(&instrument, Some(quantity), None);
                engine.process_modify(&modify, account_id);
            }
            None => engine.process_cancel(&cancel_bracket_entry(&instrument), account_id),
        }

        route_oto_releases(&matching_orders, engine, &mut other_engine);
    });

    let summary = event_summary(&handler);
    assert!(!engine.order_exists(exit_id));
    assert!(other_engine.order_exists(exit_id));
    let exit = cache.borrow().order(&exit_id).unwrap().clone();
    assert_eq!(
        exit.quantity(),
        Quantity::from(exit_quantity),
        "{summary:?}"
    );
    assert!(!exit.is_quote_quantity(), "{summary:?}");
    assert_eq!(exit.status(), OrderStatus::Accepted, "{summary:?}");
    assert_eq!(
        count_exit_events(&handler, &OrderEventType::Updated),
        1,
        "{summary:?}"
    );
    assert_eq!(
        count_exit_events(&handler, &OrderEventType::Canceled),
        0,
        "{summary:?}"
    );
}

// Under the full trigger an exit on another instrument is held, in neither engine's book, until
// the entry completes. Its own engine receives the release and uses its size precision.
#[rstest]
#[case::cancel(None, false, OrderStatus::Canceled, "10.000")]
#[case::reduce_to_filled(None, true, OrderStatus::Accepted, "4.000")]
#[case::reduce_to_filled_finer_sizes(Some(5), true, OrderStatus::Accepted, "4.000")]
#[case::reduce_to_filled_whole_sizes(Some(0), true, OrderStatus::Accepted, "4")]
fn test_full_trigger_entry_holds_exit_on_another_instrument(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    account_id: AccountId,
    #[case] size_precision: Option<u8>,
    #[case] reduce_to_filled: bool,
    #[case] exit_status: OrderStatus,
    #[case] exit_quantity: &str,
    #[values(false, true)] deferred: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let mut other = other_instrument(crypto_perpetual_ethusdt);
    if let Some(precision) = size_precision {
        other = crypto_perpetual_with_size_precision(
            other,
            precision,
            if precision == 0 { "1" } else { "0.00001" },
        );
    }

    let mut exit = exit_on_another_instrument(&other, OrderType::Limit);
    if size_precision == Some(0) {
        exit.quantity(Quantity::from("10"));
    }
    let config = OrderMatchingEngineConfig {
        oto_full_trigger: true,
        ..engine_config()
    };

    let (mut engine, mut other_engine, cache, handler, matching_orders) =
        submit_entry_with_exit_on_another_instrument(
            &instrument,
            &other,
            account_id,
            config,
            &exit.build(),
        );
    let exit_id = ClientOrderId::from(BRACKET_TP_ID);
    submit_exit_on_another_instrument(&mut other_engine, &cache, account_id, None);
    add_then_remove_liquidity(
        &mut engine,
        &instrument,
        OrderSide::Sell,
        "1500.00",
        "4.000",
        1,
    );
    route_oto_releases(&matching_orders, &mut engine, &mut other_engine);
    assert!(!engine.order_exists(exit_id));
    assert!(!other_engine.order_exists(exit_id));

    run_with_dispatch(&mut engine, deferred, |engine| {
        if reduce_to_filled {
            let modify = modify_bracket_entry(&instrument, Some("4.000"), None);
            engine.process_modify(&modify, account_id);
        } else {
            engine.process_cancel(&cancel_bracket_entry(&instrument), account_id);
        }

        route_oto_releases(&matching_orders, engine, &mut other_engine);
    });

    let summary = event_summary(&handler);
    assert!(!engine.order_exists(exit_id));
    assert_eq!(other_engine.order_exists(exit_id), reduce_to_filled);
    let exit = cache.borrow().order(&exit_id).unwrap().clone();
    assert_eq!(exit.status(), exit_status, "{summary:?}");

    if reduce_to_filled {
        assert_eq!(exit.quantity().precision, other.size_precision());
    }

    if !reduce_to_filled {
        let cancels: Vec<_> = get_order_event_handler_messages(&handler)
            .into_iter()
            .filter_map(|event| match event {
                OrderEventAny::Canceled(cancel) if cancel.client_order_id == exit_id => {
                    Some(cancel)
                }
                _ => None,
            })
            .collect();

        assert_eq!(cancels.len(), 1);
        assert_eq!(
            cancels[0].venue_order_id,
            Some(VenueOrderId::from("BINANCE-2-1"))
        );
    }

    assert_eq!(
        exit.quantity(),
        Quantity::from(exit_quantity),
        "{summary:?}"
    );
    assert_eq!(
        count_exit_events(&handler, &OrderEventType::Canceled),
        usize::from(!reduce_to_filled),
        "{summary:?}"
    );
}

// The exit covers the whole units of the entry's fills on an instrument with whole-unit sizes, and
// is canceled when there are none. A stop holding the quote quantity 320 converts by that
// instrument, to 3 at its 100.00 trigger price.
#[rstest]
#[case::whole_units("4.700", None, OrderStatus::Accepted, "4")]
#[case::no_whole_unit("0.700", None, OrderStatus::Canceled, "10")]
#[case::quote_quantity_stop("4.700", Some("320"), OrderStatus::Accepted, "3")]
fn test_oto_entry_sizes_exit_to_the_size_precision_of_another_instrument(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    account_id: AccountId,
    #[case] entry_filled: &str,
    #[case] stop_notional: Option<&str>,
    #[case] exit_status: OrderStatus,
    #[case] exit_quantity: &str,
    #[values(false, true)] deferred: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let other =
        crypto_perpetual_with_size_precision(other_instrument(crypto_perpetual_ethusdt), 0, "1");
    let exit_type = if stop_notional.is_some() {
        OrderType::StopMarket
    } else {
        OrderType::Limit
    };
    let mut exit = exit_on_another_instrument(&other, exit_type);
    exit.quantity(Quantity::from(stop_notional.unwrap_or("10")))
        .quote_quantity(stop_notional.is_some());
    let (mut engine, mut other_engine, cache, handler, matching_orders) =
        submit_entry_with_exit_on_another_instrument(
            &instrument,
            &other,
            account_id,
            engine_config(),
            &exit.build(),
        );
    let exit_id = ClientOrderId::from(BRACKET_TP_ID);
    add_then_remove_liquidity(
        &mut engine,
        &instrument,
        OrderSide::Sell,
        "1500.00",
        entry_filled,
        1,
    );
    route_oto_releases(&matching_orders, &mut engine, &mut other_engine);
    submit_exit_on_another_instrument(&mut other_engine, &cache, account_id, None);
    assert!(other_engine.order_exists(exit_id));

    run_with_dispatch(&mut engine, deferred, |engine| {
        engine.process_cancel(&cancel_bracket_entry(&instrument), account_id);
        route_oto_releases(&matching_orders, engine, &mut other_engine);
    });

    let summary = event_summary(&handler);
    let cache = cache.borrow();
    let exit = cache.order(&exit_id).unwrap();
    assert_eq!(exit.status(), exit_status, "{summary:?}");
    assert_eq!(
        exit.quantity(),
        Quantity::from(exit_quantity),
        "{summary:?}"
    );
    assert_eq!(exit.quantity().precision, 0, "{summary:?}");
    assert!(!exit.is_quote_quantity(), "{summary:?}");
}

// Parent sizing observes the other engine's acceptance and cancellation before cache delivery
#[rstest]
#[case::accepted(false, OrderStatus::Accepted)]
#[case::canceled(true, OrderStatus::Canceled)]
fn test_deferred_events_on_another_instrument_then_entry_cancel(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    account_id: AccountId,
    #[case] exit_canceled: bool,
    #[case] exit_status: OrderStatus,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let other = other_instrument(crypto_perpetual_ethusdt);
    let (mut engine, mut other_engine, cache, handler, matching_orders) =
        submit_entry_with_exit_on_another_instrument(
            &instrument,
            &other,
            account_id,
            engine_config(),
            &exit_on_another_instrument(&other, OrderType::Limit).build(),
        );
    add_then_remove_liquidity(
        &mut engine,
        &instrument,
        OrderSide::Sell,
        "1500.00",
        "4.000",
        1,
    );
    route_oto_releases(&matching_orders, &mut engine, &mut other_engine);
    if exit_canceled {
        submit_exit_on_another_instrument(&mut other_engine, &cache, account_id, None);
    }

    // One queue for the submit and both engines, as the sandbox dispatches their events
    let pending = Rc::new(RefCell::new(Vec::new()));

    for engine in [&mut engine, &mut other_engine] {
        let events = pending.clone();
        engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
    }

    if exit_canceled {
        other_engine.process_cancel(&cancel_bracket_order(&other, BRACKET_TP_ID), account_id);
    } else {
        submit_exit_on_another_instrument(
            &mut other_engine,
            &cache,
            account_id,
            Some(pending.as_ref()),
        );
    }
    engine.process_cancel(&cancel_bracket_entry(&instrument), account_id);

    for event in pending.borrow_mut().drain(..) {
        msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), event);
    }

    let summary = event_summary(&handler);
    let exit_id = ClientOrderId::from(BRACKET_TP_ID);
    let exit = cache.borrow().order(&exit_id).unwrap().clone();
    assert_eq!(exit.status(), exit_status, "{summary:?}");
    assert_eq!(
        exit.quantity(),
        Quantity::from(if exit_canceled { "10.000" } else { "4.000" }),
        "{summary:?}"
    );
    assert_eq!(
        count_exit_events(&handler, &OrderEventType::Updated),
        usize::from(!exit_canceled),
        "{summary:?}"
    );
    assert_eq!(
        count_exit_events(&handler, &OrderEventType::Canceled),
        usize::from(exit_canceled),
        "{summary:?}"
    );
}

// A released exit expires in its own engine before its parent cancels under deferred dispatch
#[rstest]
fn test_deferred_expiry_of_released_exit_on_another_instrument_then_entry_cancel(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    account_id: AccountId,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt.clone());
    let other = other_instrument(crypto_perpetual_ethusdt);
    let mut exit = exit_on_another_instrument(&other, OrderType::Limit);
    exit.time_in_force(TimeInForce::Gtd)
        .expire_time(UnixNanos::from(BRACKET_EXPIRE_NS));
    let (mut engine, mut other_engine, cache, handler, matching_orders) =
        submit_entry_with_exit_on_another_instrument(
            &instrument,
            &other,
            account_id,
            engine_config(),
            &exit.build(),
        );
    let exit_id = ClientOrderId::from(BRACKET_TP_ID);
    submit_exit_on_another_instrument(&mut other_engine, &cache, account_id, None);
    add_then_remove_liquidity(
        &mut engine,
        &instrument,
        OrderSide::Sell,
        "1500.00",
        "4.000",
        1,
    );
    route_oto_releases(&matching_orders, &mut engine, &mut other_engine);
    assert!(other_engine.order_exists(exit_id));

    run_with_dispatch(&mut other_engine, true, |other_engine| {
        close_bracket_entry(
            other_engine,
            &other,
            account_id,
            BracketEntryClose::Expire,
            "4.000",
        );
        assert!(!other_engine.order_exists(exit_id));
        engine.process_cancel(&cancel_bracket_entry(&instrument), account_id);
        assert!(matching_orders.pop_command().is_none());
    });

    let summary = event_summary(&handler);
    let exit = cache.borrow().order(&exit_id).unwrap().clone();
    assert_eq!(exit.status(), OrderStatus::Expired, "{summary:?}");
    assert_eq!(exit.quantity(), Quantity::from("10.000"), "{summary:?}");

    for event_type in [OrderEventType::Updated, OrderEventType::Canceled] {
        assert_eq!(count_exit_events(&handler, &event_type), 0, "{summary:?}");
    }
}

fn route_oto_releases(
    orders: &MatchingOrders,
    parent: &mut CachingEngine,
    child: &mut CachingEngine,
) {
    while let Some(command) = orders.pop_command() {
        assert_eq!(command.instrument_id(), child.instrument.id());
        child.process_oto_command(&command);

        if let OtoCommand::Release {
            parent_order_id,
            parent_quantity: Some(quantity),
            ..
        } = command
        {
            parent.process_oto_resize(parent_order_id, quantity);
        }
    }
}

#[rstest]
#[case::stop_market(OrderType::StopMarket, false)]
#[case::stop_limit(OrderType::StopLimit, false)]
#[case::market_if_touched(OrderType::MarketIfTouched, true)]
#[case::limit_if_touched(OrderType::LimitIfTouched, true)]
fn test_mark_price_stop_uses_mark_and_fills_from_book(
    #[case] order_type: OrderType,
    #[case] touched: bool,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(BookType::L1_MBP, BookType::L2_MBP)] book_type: BookType,
    #[values(false, true)] trade_execution: bool,
    #[values(false, true)] amended: bool,
    #[values(false, true)] initial_mark: bool,
) {
    let instrument_eth_usdt = instrument_eth_usdt(crypto_perpetual_ethusdt());
    let order_event_handler = order_event_handler();
    let account_id = account_id();
    let instrument_id = instrument_eth_usdt.id();

    let config = OrderMatchingEngineConfig {
        trade_execution,
        ..Default::default()
    };

    let mut engine = build_caching_engine(
        instrument_eth_usdt,
        book_type,
        None,
        None,
        None,
        Some(config),
    );
    let crosses_above = (side == OrderSide::Buy) != touched;

    let (trigger, amended_trigger, crossed) = if crosses_above {
        ("1505.00", "1506.00", "1510.00")
    } else {
        ("1495.00", "1494.00", "1490.00")
    };

    let quote = |bid: &str, ask: &str, ts: u64| {
        QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from(ask),
            Quantity::from("10.000"),
            Quantity::from("10.000"),
            ts.into(),
            ts.into(),
        )
    };

    let apply_quote = |engine: &mut CachingEngine, quote: &QuoteTick| {
        if book_type == BookType::L1_MBP {
            engine.process_quote_tick(quote);
        } else {
            engine
                .process_order_book_delta(&OrderBookDelta::clear(
                    instrument_id,
                    0,
                    quote.ts_event,
                    quote.ts_init,
                ))
                .unwrap();

            for (side, price, id) in [
                (OrderSide::Buy, quote.bid_price, 1),
                (OrderSide::Sell, quote.ask_price, 2),
            ] {
                let delta = OrderBookDelta::new(
                    instrument_id,
                    BookAction::Update,
                    BookOrder::new(side, price, Quantity::from("10.000"), id),
                    0,
                    0,
                    quote.ts_event,
                    quote.ts_init,
                );
                engine.process_order_book_delta(&delta).unwrap();
            }
        }
    };

    apply_quote(&mut engine, &quote("1499.00", "1501.00", 1));
    if initial_mark {
        engine.process_mark_price(&MarkPriceUpdate::new(
            instrument_id,
            Price::from("1500.00"),
            1.into(),
            1.into(),
        ));
    }

    let mut trigger_price = Price::from(trigger);
    let id = ClientOrderId::from("MARK-STOP");

    let mut order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument_id)
        .client_order_id(id)
        .side(side)
        .quantity(Quantity::from("1.000"))
        .price(Price::from(match side {
            OrderSide::Buy => "1600.00",
            OrderSide::Sell => "1400.00",
        }))
        .trigger_price(trigger_price)
        .trigger_type(TriggerType::MarkPrice)
        .submit(true)
        .build();

    engine.process_order(&mut order, account_id);
    assert_eq!(
        get_order_event_handler_messages(&order_event_handler).len(),
        1
    );
    assert!(engine.order_exists(id));
    clear_order_event_handler_messages(&order_event_handler);

    apply_quote(&mut engine, &quote(crossed, crossed, 2));
    engine.process_trade_tick(&TradeTick::new(
        instrument_id,
        Price::from(crossed),
        Quantity::from("1.000"),
        AggressorSide::NoAggressor,
        TradeId::from("CROSSING-LAST"),
        3.into(),
        3.into(),
    ));

    if amended {
        trigger_price = Price::from(amended_trigger);

        let command = ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            instrument_id,
            id,
            order.venue_order_id(),
            None,
            None,
            Some(Price::from(amended_trigger)),
            UUID4::new(),
            4.into(),
            None,
            None,
        );
        engine.process_modify(&command, account_id);
        let events = get_order_event_handler_messages(&order_event_handler);

        let [OrderEventAny::Updated(event)] = events.as_slice() else {
            panic!("expected only the trigger amendment, received {events:?}");
        };

        assert_eq!(event.client_order_id, id);
        assert_eq!(event.trigger_price, Some(Price::from(amended_trigger)));
        clear_order_event_handler_messages(&order_event_handler);
        engine.process_mark_price(&MarkPriceUpdate::new(
            instrument_id,
            Price::from(trigger),
            4.into(),
            4.into(),
        ));
    }

    assert!(get_order_event_handler_messages(&order_event_handler).is_empty());
    assert!(engine.order_exists(id));

    apply_quote(&mut engine, &quote("1499.00", "1501.00", 5));
    engine.process_mark_price(&MarkPriceUpdate::new(
        instrument_id,
        trigger_price,
        6.into(),
        6.into(),
    ));
    let events = get_order_event_handler_messages(&order_event_handler);

    let fills: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();

    let [fill] = fills.as_slice() else {
        panic!("expected one fill, received {events:?}");
    };

    assert_eq!(fill.client_order_id, id);
    assert_eq!(fill.order_type, order_type);
    assert_eq!(fill.order_side, side);
    assert_eq!(fill.last_qty, Quantity::from("1.000"));
    assert_eq!(
        fill.last_px,
        Price::from(match side {
            OrderSide::Buy => "1501.00",
            OrderSide::Sell => "1499.00",
        })
    );
    assert_eq!(fill.ts_event, UnixNanos::default());
    assert!(!engine.order_exists(id));
    assert_eq!(engine.best_bid_price(), Some(Price::from("1499.00")));
    assert_eq!(engine.best_ask_price(), Some(Price::from("1501.00")));
}
