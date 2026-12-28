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

//! Tests module for `ExecutionEngine`.

use std::{
    cell::RefCell,
    collections::HashSet,
    future::Future,
    pin::pin,
    rc::Rc,
    str::FromStr,
    sync::Once,
    task::{Context, Poll, Waker},
};

use ahash::AHashSet;
use log::{Level, LevelFilter, Log, Metadata, Record};
use nautilus_common::{
    cache::{Cache, CacheSnapshotRef},
    clients::ExecutionClient,
    clock::{self, Clock, VirtualClock},
    messages::{
        ExecutionReport,
        execution::{
            BatchCancelOrders, BatchModifyOrders, CancelAllOrders, CancelOrder, ModifyOrder,
            QueryAccount, QueryOrder, SubmitOrder, SubmitOrderList, TradingCommand,
        },
    },
    msgbus::{
        self, MessageBus, MessagingSwitchboard, TypedHandler, TypedIntoHandler, get_message_bus,
        set_message_bus,
        stubs::{
            TypedIntoMessageSavingHandler, get_any_saving_handler,
            get_typed_into_message_saving_handler,
        },
        switchboard,
    },
    timer::{TimeEvent, TimeEventCallback},
};
use nautilus_core::{
    DurationNanos, Params, UUID4, UnixNanos,
    datetime::{NANOSECONDS_IN_MINUTE, NANOSECONDS_IN_SECOND},
};
use nautilus_execution::{
    engine::{
        ExecutionEngine, PositionStateSnapshot,
        config::ExecutionEngineConfig,
        held_reports::{REPORT_HOLD_CAPACITY, REPORT_HOLD_TIMEOUT},
        stubs::StubExecutionClient,
    },
    reconciliation::RECONCILIATION_ORDER_TAG,
};
use nautilus_model::{
    accounts::{AccountAny, CashAccount},
    data::{InstrumentClose, QuoteTick},
    enums::{
        AccountType, AssetClass, ContingencyType, InstrumentCloseType, LiquiditySide, OmsType,
        OrderSide, OrderStatus, OrderType, PositionSide, TimeInForce, TriggerType,
    },
    events::{
        AccountState, OrderCancelRejected, OrderCanceled, OrderEventAny, OrderExpired,
        OrderFillVoided, OrderFilled, OrderModifyRejected, OrderPendingCancel, OrderPendingUpdate,
        OrderRejected, OrderUpdated, PositionEvent, PositionOpened,
        order::spec::{
            OrderCancelDeniedSpec, OrderCancelRejectedSpec, OrderCanceledSpec, OrderDeniedSpec,
            OrderExpiredSpec, OrderFillVoidedSpec, OrderFilledSpec, OrderModifyDeniedSpec,
            OrderModifyRejectedSpec, OrderPendingCancelSpec, OrderPendingUpdateSpec,
            OrderRejectedSpec, OrderTriggeredSpec, OrderUpdatedSpec,
        },
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, OrderListId, PositionId,
        StrategyId, Symbol, TradeId, TraderId, Venue, VenueOrderId,
    },
    instruments::{
        CryptoOption, CurrencyPair, FuturesContract, Instrument, InstrumentAny,
        stubs::{audusd_sim, binary_option, crypto_option_btc_deribit, gbpusd_sim},
    },
    orders::{
        FILL_REPORT_ORDER_TAG, Order, OrderAny, OrderList,
        builder::OrderTestBuilder,
        stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
    },
    position::{Position, PositionReplayEvent},
    reports::{
        ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport,
        mass_status::OptionDelivery,
    },
    stubs::{TestDefault, stub_position_long, stub_position_short},
    types::{
        AccountBalance, Currency, MarginBalance, Money, Price, Quantity, fixed::FIXED_PRECISION,
    },
};
use rstest::*;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::Value;
use ustr::Ustr;

use crate::cache_database::{FailNthAddOrderDatabase, FailNthAddOrderDatabaseControl};

#[fixture]
fn test_clock() -> Rc<RefCell<dyn clock::Clock>> {
    Rc::new(RefCell::new(VirtualClock::new()))
}

#[fixture]
fn test_cache() -> Rc<RefCell<Cache>> {
    Rc::new(RefCell::new(Cache::default()))
}

#[fixture]
fn execution_engine() -> ExecutionEngine {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    ExecutionEngine::new(clock, cache, None)
}

#[fixture]
fn execution_engine_with_config() -> ExecutionEngine {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: true,
        snapshot_orders: true,
        snapshot_positions: true,
        manage_own_order_books: false,
        ..Default::default()
    };

    ExecutionEngine::new(clock, cache, Some(config))
}

fn futures_contract_xcme() -> FuturesContract {
    FuturesContract::builder()
        .instrument_id(InstrumentId::from("ESM6.XCME"))
        .raw_symbol(Symbol::from("ESM6"))
        .asset_class(AssetClass::Index)
        .exchange(Ustr::from("XCME"))
        .underlying(Ustr::from("ES"))
        // Activation: 2026-04-06 00:00:00 UTC
        .activation_ns(UnixNanos::from(1_775_433_600_000_000_000))
        // Expiration: 2026-06-17 16:00:00 UTC
        .expiration_ns(UnixNanos::from(1_781_712_000_000_000_000))
        .currency(Currency::USD())
        .price_precision(2)
        .price_increment(Price::from("0.25"))
        .multiplier(Quantity::from(50))
        .lot_size(Quantity::from(1))
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap()
}

#[fixture]
fn stub_client() -> StubExecutionClient {
    StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::from("TEST-ACCOUNT"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    )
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

fn build_order_canceled(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    venue_order_id: Option<VenueOrderId>,
    account_id: Option<AccountId>,
) -> OrderCanceled {
    OrderCanceledSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .maybe_venue_order_id(venue_order_id)
        .maybe_account_id(account_id)
        .build()
}

fn cached_order_or(execution_engine: &ExecutionEngine, order: &OrderAny) -> OrderAny {
    execution_engine
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .map_or_else(|| order.clone(), |cached| cached.clone())
}

fn build_order_expired(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    account_id: AccountId,
) -> OrderExpired {
    OrderExpiredSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .venue_order_id(venue_order_id)
        .account_id(account_id)
        .build()
}

fn build_order_rejected(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    account_id: AccountId,
) -> OrderRejected {
    OrderRejectedSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .account_id(account_id)
        .reason(Ustr::from("INSUFFICIENT_MARGIN"))
        .build()
}

fn build_order_pending_update(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    account_id: AccountId,
    venue_order_id: Option<VenueOrderId>,
) -> OrderPendingUpdate {
    OrderPendingUpdateSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .account_id(account_id)
        .maybe_venue_order_id(venue_order_id)
        .build()
}

fn build_order_pending_cancel(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    account_id: AccountId,
    venue_order_id: Option<VenueOrderId>,
) -> OrderPendingCancel {
    OrderPendingCancelSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .account_id(account_id)
        .maybe_venue_order_id(venue_order_id)
        .build()
}

fn build_order_modify_rejected(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    account_id: AccountId,
    venue_order_id: Option<VenueOrderId>,
) -> OrderModifyRejected {
    OrderModifyRejectedSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .account_id(account_id)
        .maybe_venue_order_id(venue_order_id)
        .build()
}

fn build_order_cancel_rejected(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    account_id: AccountId,
    venue_order_id: Option<VenueOrderId>,
) -> OrderCancelRejected {
    OrderCancelRejectedSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .account_id(account_id)
        .maybe_venue_order_id(venue_order_id)
        .build()
}

#[expect(clippy::too_many_arguments)]
fn build_order_updated(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    quantity: Quantity,
    venue_order_id: Option<VenueOrderId>,
    account_id: Option<AccountId>,
    price: Option<Price>,
    trigger_price: Option<Price>,
    protection_price: Option<Price>,
    is_quote_quantity: bool,
) -> OrderUpdated {
    OrderUpdatedSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .quantity(quantity)
        .maybe_venue_order_id(venue_order_id)
        .maybe_account_id(account_id)
        .maybe_price(price)
        .maybe_trigger_price(trigger_price)
        .maybe_protection_price(protection_price)
        .is_quote_quantity(is_quote_quantity)
        .build()
}

#[rstest]
fn test_register_client_success(
    mut execution_engine: ExecutionEngine,
    stub_client: StubExecutionClient,
) {
    let client_id = stub_client.client_id();

    let result = execution_engine.register_client(Box::new(stub_client));

    assert!(
        result.is_ok(),
        "Failed to register client: {:?}",
        result.err()
    );
    assert!(
        execution_engine.get_client(&client_id).is_some(),
        "Client should be registered and retrievable"
    );
}

#[rstest]
fn test_client_ids_preserve_registration_order(mut execution_engine: ExecutionEngine) {
    // Pin IndexMap iteration order on ExecutionEngine.clients: client_ids() drives
    // routing dispatch via get_clients_for_orders, so the registration order must
    // appear in the returned Vec across runs.
    for (id, venue) in [
        ("ZULU", Venue::from("ZULU")),
        ("ALPHA", Venue::from("ALPHA")),
        ("MIKE", Venue::from("MIKE")),
    ] {
        let client = StubExecutionClient::new(
            ClientId::from(id),
            AccountId::from("TEST-ACCOUNT"),
            venue,
            OmsType::Netting,
            None,
        );
        execution_engine.register_client(Box::new(client)).unwrap();
    }

    let ids = execution_engine.client_ids();

    assert_eq!(
        ids,
        vec![
            ClientId::from("ZULU"),
            ClientId::from("ALPHA"),
            ClientId::from("MIKE"),
        ],
    );
}

#[rstest]
fn test_register_venue_routing_success(
    mut execution_engine: ExecutionEngine,
    stub_client: StubExecutionClient,
) {
    let client_id = stub_client.client_id();
    let venue = Venue::test_default();

    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let result = execution_engine.register_venue_routing(client_id, venue);

    assert!(
        result.is_ok(),
        "Failed to register venue routing: {:?}",
        result.err()
    );
    assert!(
        execution_engine.get_client(&client_id).is_some(),
        "Client should still be registered after venue routing"
    );
}

#[rstest]
fn test_duplicate_client_registration_does_not_select_venue_route(
    mut execution_engine: ExecutionEngine,
    stub_client: StubExecutionClient,
) {
    let client_id = stub_client.client_id();
    execution_engine
        .register_client(Box::new(stub_client.clone()))
        .unwrap();

    let result = execution_engine.register_client(Box::new(stub_client));
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim().id())
        .quantity(Quantity::from(1))
        .build();

    assert_eq!(
        result.unwrap_err().to_string(),
        format!("Client already registered with ID {client_id}")
    );
    assert!(execution_engine.get_clients_for_orders(&[order]).is_empty());
}

fn binary_settlement_engine(subscribe: bool) -> (Rc<RefCell<ExecutionEngine>>, InstrumentAny) {
    binary_settlement_engine_from(subscribe, None, Cache::default())
}

fn binary_settlement_engine_from(
    subscribe: bool,
    config: Option<ExecutionEngineConfig>,
    cache: Cache,
) -> (Rc<RefCell<ExecutionEngine>>, InstrumentAny) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(cache));
    let instrument = InstrumentAny::BinaryOption(binary_option());
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    cache
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();
    let engine = Rc::new(RefCell::new(ExecutionEngine::new(clock, cache, config)));

    if subscribe {
        ExecutionEngine::subscribe_venue_instrument_closes(&engine, instrument.id().venue);
    }

    (engine, instrument)
}

#[expect(clippy::too_many_arguments)]
fn fill_binary_order(
    engine: &Rc<RefCell<ExecutionEngine>>,
    instrument: &InstrumentAny,
    strategy_id: &str,
    order_id: &str,
    side: OrderSide,
    quantity: &str,
    price: &str,
    ts_event: u64,
) -> OrderAny {
    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(TraderId::test_default())
        .strategy_id(StrategyId::from(strategy_id))
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from(order_id))
        .side(side)
        .quantity(Quantity::from(quantity))
        .build();
    let venue_order_id = VenueOrderId::from(format!("V-{order_id}").as_str());
    engine
        .borrow()
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let mut fill = build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        venue_order_id,
        AccountId::test_default(),
        TradeId::from(format!("T-{order_id}").as_str()),
        side,
        OrderType::Market,
        Quantity::from(quantity),
        Price::from(price),
        instrument.quote_currency(),
        LiquiditySide::Taker,
        None,
        Some(Money::from_decimal(dec!(0.10), instrument.quote_currency()).unwrap()),
    );
    fill.ts_event = UnixNanos::from(ts_event);

    let mut engine = engine.borrow_mut();
    engine.process(&TestOrderEventStubs::submitted(
        &order,
        AccountId::test_default(),
    ));
    engine.process(&TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        venue_order_id,
    ));
    engine.process(&OrderEventAny::Filled(fill));

    order
}

fn publish_contract_expired(instrument: &InstrumentAny, close_price: &str) -> InstrumentClose {
    let close = InstrumentClose::new(
        instrument.id(),
        Price::from(close_price),
        InstrumentCloseType::ContractExpired,
        UnixNanos::from(300),
        UnixNanos::from(301),
    );
    msgbus::publish_any(
        switchboard::get_instrument_close_topic(instrument.id()),
        &close,
    );
    close
}

fn capture_position_events() -> (Rc<RefCell<Vec<PositionEvent>>>, TypedHandler<PositionEvent>) {
    let received = Rc::new(RefCell::new(Vec::<PositionEvent>::new()));

    let handler = TypedHandler::from({
        let received = received.clone();
        move |event: &PositionEvent| received.borrow_mut().push(event.clone())
    });

    msgbus::subscribe_position_events("events.position.*".into(), handler.clone(), None);
    (received, handler)
}

fn netting_position(
    engine: &Rc<RefCell<ExecutionEngine>>,
    instrument: &InstrumentAny,
    strategy_id: &str,
) -> Option<Position> {
    let engine = engine.borrow();
    let cache = engine.cache().borrow();
    cache
        .positions(
            None,
            Some(&instrument.id()),
            Some(&StrategyId::from(strategy_id)),
            None,
            None,
        )
        .first()
        .map(|position| position.cloned())
}

#[rstest]
#[case::inverse_long(true, OrderSide::Buy, "0.30", dec!(0.008))]
#[case::inverse_short(true, OrderSide::Sell, "0.30", dec!(-0.012))]
#[case::linear_long_worthless(false, OrderSide::Buy, "0.00", dec!(-0.022))]
#[case::linear_short_worthless(false, OrderSide::Sell, "0.00", dec!(0.018))]
#[case::linear_long_above_one(false, OrderSide::Buy, "1.20", dec!(0.098))]
fn test_option_delivery_settles_only_matching_account(
    mut crypto_option_btc_deribit: CryptoOption,
    #[case] inverse: bool,
    #[case] side: OrderSide,
    #[case] payout: &str,
    #[case] pnl: Decimal,
) {
    let (engine, _) = binary_settlement_engine(false);

    let currency = if inverse {
        Currency::BTC()
    } else {
        Currency::USDC()
    };

    crypto_option_btc_deribit.is_inverse = inverse;
    crypto_option_btc_deribit.quote_currency = currency;
    crypto_option_btc_deribit.settlement_currency = currency;
    let expiration = crypto_option_btc_deribit.expiration_ns;
    let instrument = InstrumentAny::CryptoOption(crypto_option_btc_deribit);
    let instrument_id = instrument.id();
    let account = AccountId::from("DERIBIT-001");
    let other_account = AccountId::from("DERIBIT-002");
    let position_id = PositionId::from("FIRST");
    let other_position_id = PositionId::from("SECOND");
    let trade_id = TradeId::from("T-001");
    let qty = Quantity::from("0.1");
    let commission = Money::from_decimal(dec!(0.002), currency).unwrap();
    let fill = build_order_filled(
        TraderId::test_default(),
        StrategyId::from("S-001"),
        instrument_id,
        ClientOrderId::from("O-001"),
        VenueOrderId::from("V-001"),
        account,
        trade_id,
        side,
        OrderType::Market,
        qty,
        Price::from("0.20"),
        currency,
        LiquiditySide::Taker,
        Some(position_id),
        Some(commission),
    );
    let position = Position::new(&instrument, fill.clone());
    let mut other_fill = fill.clone();
    other_fill.account_id = other_account;
    other_fill.position_id = Some(other_position_id);
    let other_position = Position::new(&instrument, other_fill);
    let cache = engine.borrow().cache().clone();

    {
        let mut cache = cache.borrow_mut();
        cache.add_instrument(instrument).unwrap();
        cache
            .add_position_without_order(&position, OmsType::Netting)
            .unwrap();
        cache
            .add_position_without_order(&other_position, OmsType::Netting)
            .unwrap();
    }

    let close = InstrumentClose::new(
        instrument_id,
        Price::from(payout),
        InstrumentCloseType::ContractExpired,
        expiration,
        expiration,
    );

    let mut status = ExecutionMassStatus::new(
        ClientId::from("DERIBIT"),
        account,
        instrument_id.venue,
        expiration,
        None,
    );

    let signed_qty = position.signed_decimal_qty();

    let mut delivery = OptionDelivery {
        close,
        signed_qty: signed_qty + signed_qty,
    };

    let (events, handler) = capture_position_events();

    status.set_option_deliveries(vec![delivery.clone()]);
    engine.borrow_mut().reconcile_execution_mass_status(&status);
    assert!(cache.borrow().is_position_open(&position_id));
    assert!(events.borrow().is_empty());

    delivery.signed_qty = signed_qty;
    status.set_option_deliveries(vec![delivery]);
    engine.borrow_mut().reconcile_execution_mass_status(&status);
    engine.borrow_mut().reconcile_execution_mass_status(&status);
    msgbus::unsubscribe_position_events("events.position.*".into(), &handler);

    let cache = cache.borrow();
    let position = cache.position_owned(&position_id).unwrap();
    let expected_pnl = Money::from_decimal(pnl, currency).unwrap();
    let events = events.borrow();

    let [PositionEvent::PositionClosed(event)] = events.as_slice() else {
        panic!("expected one close event, was {events:?}");
    };

    assert_eq!(event.account_id, account);
    assert_eq!(event.last_qty, qty);
    assert_eq!(event.last_px, close.close_price);
    assert_eq!(event.realized_pnl, Some(expected_pnl));
    assert_eq!(event.closing_order_id, None);
    assert_eq!(event.ts_event, expiration);
    assert_eq!(position.events, vec![fill]);
    assert_eq!(position.realized_pnl, Some(expected_pnl));
    assert!(matches!(
        position.replay_events.last(),
        Some(PositionReplayEvent::InstrumentClosed(recorded)) if *recorded == close
    ));
    assert!(cache.is_position_closed(&position_id));
    assert!(cache.is_position_open(&other_position_id));
}

#[rstest]
fn test_native_settlement_rejects_unsupported_binary_option_venue() {
    let (engine, instrument) = binary_settlement_engine(false);

    let order = fill_binary_order(
        &engine,
        &instrument,
        "S-001",
        "O-OPEN",
        OrderSide::Buy,
        "5.00",
        "0.40",
        100,
    );

    let mut receipt = FillReport::new(
        AccountId::test_default(),
        instrument.id(),
        VenueOrderId::from("NATIVE-SETTLEMENT"),
        TradeId::from("T-SETTLEMENT"),
        OrderSide::Sell,
        order.quantity(),
        Price::from("1.00"),
        Money::zero(instrument.quote_currency()),
        LiquiditySide::NoLiquiditySide,
        None,
        None,
        UnixNanos::from(300),
        UnixNanos::from(301),
        None,
    );

    receipt.is_settlement = true;

    assert!(!engine.borrow().reconcile_position_settlement(&receipt));
    let position = netting_position(&engine, &instrument, "S-001").unwrap();
    assert_eq!(position.side, PositionSide::Long);
    assert_eq!(position.quantity, order.quantity());
    assert_eq!(position.ts_closed, None);
}

#[rstest]
#[case::winner("1.000", dec!(5.90), dec!(1.50))]
#[case::loser("0.000", dec!(-4.10), dec!(-2.50))]
fn test_instrument_close_settles_open_binary_positions(
    #[case] close_price: &str,
    #[case] expected_pnl_first: Decimal,
    #[case] expected_pnl_second: Decimal,
) {
    let (engine, instrument) = binary_settlement_engine(true);
    fill_binary_order(
        &engine,
        &instrument,
        "S-001",
        "O-001",
        OrderSide::Buy,
        "10.00",
        "0.400",
        100,
    );
    fill_binary_order(
        &engine,
        &instrument,
        "S-002",
        "O-002",
        OrderSide::Buy,
        "4.00",
        "0.600",
        200,
    );
    let (received, handler) = capture_position_events();

    let close = publish_contract_expired(&instrument, close_price);
    msgbus::unsubscribe_position_events("events.position.*".into(), &handler);

    let first = netting_position(&engine, &instrument, "S-001").unwrap();
    let second = netting_position(&engine, &instrument, "S-002").unwrap();

    let mut closed_events: Vec<_> = received
        .borrow()
        .iter()
        .map(|event| match event {
            PositionEvent::PositionClosed(closed) => closed.clone(),
            other => panic!("expected position closed event, was {other:?}"),
        })
        .collect();

    closed_events.sort_by_key(|closed| closed.strategy_id);
    let engine = engine.borrow();
    let cache = engine.cache().borrow();

    assert_eq!(closed_events.len(), 2);

    for (closed, position, last_qty, avg_px_open, duration) in [
        (&closed_events[0], &first, "10.00", 0.4, 200),
        (&closed_events[1], &second, "4.00", 0.6, 100),
    ] {
        assert_eq!(closed.trader_id, position.trader_id);
        assert_eq!(closed.strategy_id, position.strategy_id);
        assert_eq!(closed.instrument_id, instrument.id());
        assert_eq!(closed.position_id, position.id);
        assert_eq!(closed.account_id, AccountId::test_default());
        assert_eq!(closed.opening_order_id, position.opening_order_id);
        assert_eq!(closed.closing_order_id, None);
        assert_eq!(closed.entry, OrderSide::Buy);
        assert_eq!(closed.side, PositionSide::Flat);
        assert_eq!(closed.signed_qty, Decimal::ZERO);
        assert_eq!(closed.quantity, Quantity::from("0.00"));
        assert_eq!(closed.peak_quantity, Quantity::from(last_qty));
        assert_eq!(closed.last_qty, Quantity::from(last_qty));
        assert_eq!(closed.last_px, close.close_price);
        assert_eq!(closed.currency, Currency::USDC());
        assert_eq!(closed.avg_px_open, Decimal::try_from(avg_px_open).unwrap());
        assert_eq!(closed.avg_px_close, Some(close.close_price.as_decimal()));
        assert_eq!(closed.realized_return, position.realized_return);
        assert_eq!(closed.realized_pnl, position.realized_pnl);
        assert_eq!(closed.duration, DurationNanos::new(duration));
        assert_eq!(closed.unrealized_pnl, Money::from("0 USDC"));
        assert_eq!(closed.ts_opened, position.ts_opened);
        assert_eq!(closed.ts_closed, Some(close.ts_event));
        assert_eq!(closed.ts_event, close.ts_event);
        assert!(position.is_closed());
        assert!(position.is_settled());
        assert!(cache.is_position_closed(&position.id));
    }

    assert_eq!(first.realized_pnl.unwrap().as_decimal(), expected_pnl_first);
    assert_eq!(
        second.realized_pnl.unwrap().as_decimal(),
        expected_pnl_second
    );
    assert_eq!(cache.instrument_close(&instrument.id()), Some(&close));
    assert_eq!(cache.orders(None, None, None, None, None).len(), 2);
}

#[rstest]
fn test_instrument_close_repeats_keep_first_settlement() {
    let (engine, instrument) = binary_settlement_engine(true);
    fill_binary_order(
        &engine,
        &instrument,
        "S-001",
        "O-001",
        OrderSide::Buy,
        "10.00",
        "0.400",
        100,
    );
    let first_close = publish_contract_expired(&instrument, "1.000");
    let settled = netting_position(&engine, &instrument, "S-001").unwrap();
    let (received, handler) = capture_position_events();

    publish_contract_expired(&instrument, "1.000");
    publish_contract_expired(&instrument, "0.000");
    msgbus::unsubscribe_position_events("events.position.*".into(), &handler);

    let position = netting_position(&engine, &instrument, "S-001").unwrap();
    let engine = engine.borrow();
    let cache = engine.cache().borrow();

    assert!(received.borrow().is_empty());
    assert_eq!(cache.instrument_close(&instrument.id()), Some(&first_close));
    assert!(position.is_settled());
    assert_eq!(position.realized_pnl, settled.realized_pnl);
    assert_eq!(position.realized_pnl, Some(Money::from("5.90 USDC")));
    assert_eq!(position.ts_closed, settled.ts_closed);
}

#[rstest]
fn test_instrument_close_settles_open_position_at_cached_close() {
    let (engine, instrument) = binary_settlement_engine(true);
    fill_binary_order(
        &engine,
        &instrument,
        "S-001",
        "O-001",
        OrderSide::Buy,
        "10.00",
        "0.400",
        100,
    );

    let first_close = InstrumentClose::new(
        instrument.id(),
        Price::from("1.000"),
        InstrumentCloseType::ContractExpired,
        UnixNanos::from(250),
        UnixNanos::from(251),
    );
    engine
        .borrow()
        .cache()
        .borrow_mut()
        .add_instrument_close(first_close)
        .unwrap();
    let (received, handler) = capture_position_events();

    publish_contract_expired(&instrument, "0.000");
    msgbus::unsubscribe_position_events("events.position.*".into(), &handler);

    let position = netting_position(&engine, &instrument, "S-001").unwrap();
    let received = received.borrow();
    let engine = engine.borrow();
    let cache = engine.cache().borrow();

    assert_eq!(received.len(), 1);

    let PositionEvent::PositionClosed(closed) = &received[0] else {
        panic!("expected position closed event, was {:?}", received[0]);
    };

    assert_eq!(closed.last_px, first_close.close_price);
    assert_eq!(closed.ts_event, first_close.ts_event);
    assert!(position.is_settled());
    assert_eq!(position.realized_pnl, Some(Money::from("5.90 USDC")));
    assert_eq!(position.ts_closed, Some(first_close.ts_event));
    assert_eq!(cache.instrument_close(&instrument.id()), Some(&first_close));
}

#[rstest]
fn test_instrument_close_publishes_settled_position_snapshot() {
    let config = ExecutionEngineConfig {
        snapshot_positions: true,
        ..Default::default()
    };

    let (database, control) = FailNthAddOrderDatabase::create();
    let (engine, instrument) = binary_settlement_engine_from(
        true,
        Some(config),
        Cache::new(None, Some(Box::new(database))),
    );
    fill_binary_order(
        &engine,
        &instrument,
        "S-001",
        "O-001",
        OrderSide::Buy,
        "10.00",
        "0.400",
        100,
    );
    let position_id = netting_position(&engine, &instrument, "S-001").unwrap().id;
    let pattern: msgbus::MStr<msgbus::Pattern> =
        switchboard::get_snapshot_position_topic(position_id)
            .as_ref()
            .into();
    let (handler, saver) = get_any_saving_handler::<PositionStateSnapshot>(None);
    msgbus::subscribe_any(pattern, handler.clone(), None);

    publish_contract_expired(&instrument, "1.000");
    msgbus::unsubscribe_any(pattern, &handler);

    let snapshots = saver.get_messages();
    let persisted = control.position_snapshots();

    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].position.id, position_id);
    assert!(snapshots[0].position.is_settled());
    assert_eq!(
        snapshots[0].position.realized_pnl,
        Some(Money::from("5.90 USDC"))
    );
    assert_eq!(
        persisted.last().map(|snapshot| snapshot.position_id),
        Some(position_id)
    );
    assert_eq!(
        persisted.last().and_then(|snapshot| snapshot.realized_pnl),
        Some(Money::from("5.90 USDC"))
    );
}

#[rstest]
#[case::settled_position("S-001")]
#[case::no_position("S-002")]
fn test_fill_after_settlement_updates_order_without_position_change(#[case] strategy_id: &str) {
    let (engine, instrument) = binary_settlement_engine(true);
    fill_binary_order(
        &engine,
        &instrument,
        "S-001",
        "O-001",
        OrderSide::Buy,
        "10.00",
        "0.400",
        100,
    );
    publish_contract_expired(&instrument, "1.000");
    let settled = netting_position(&engine, &instrument, "S-001").unwrap();
    let (received, handler) = capture_position_events();

    let late_order = fill_binary_order(
        &engine,
        &instrument,
        strategy_id,
        "O-LATE",
        OrderSide::Buy,
        "5.00",
        "0.500",
        250,
    );
    msgbus::unsubscribe_position_events("events.position.*".into(), &handler);

    let position = netting_position(&engine, &instrument, "S-001").unwrap();
    let late_position = netting_position(&engine, &instrument, "S-002");
    let engine = engine.borrow();
    let cache = engine.cache().borrow();
    let late_order = cache.order(&late_order.client_order_id()).unwrap();

    assert!(received.borrow().is_empty());
    assert_eq!(late_order.status(), OrderStatus::Filled);
    assert_eq!(late_order.filled_qty(), Quantity::from("5.00"));
    assert!(position.is_settled());
    assert_eq!(position.quantity, Quantity::from("0.00"));
    assert_eq!(position.buy_qty, Quantity::from("10.00"));
    assert_eq!(position.realized_pnl, settled.realized_pnl);
    assert_eq!(position.ts_closed, settled.ts_closed);
    assert!(late_position.is_none());
    assert_eq!(cache.positions(None, None, None, None, None).len(), 1);
}

#[rstest]
fn test_reduce_only_fill_after_external_position_settlement_updates_order() {
    let (engine, instrument) = binary_settlement_engine(true);
    let account_id = AccountId::test_default();
    engine
        .borrow_mut()
        .register_client(Box::new(StubExecutionClient::new(
            ClientId::from("STUB"),
            account_id,
            instrument.id().venue,
            OmsType::Netting,
            None,
        )))
        .unwrap();
    fill_binary_order(
        &engine,
        &instrument,
        StrategyId::external().as_str(),
        "O-EXTERNAL",
        OrderSide::Buy,
        "10.00",
        "0.400",
        100,
    );
    let reduce_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(TraderId::test_default())
        .strategy_id(StrategyId::from("S-001"))
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-REDUCE"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("6.00"))
        .reduce_only(true)
        .build();
    engine
        .borrow()
        .cache()
        .borrow_mut()
        .add_order(
            reduce_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();

    let reduce_fill = |trade_id: &str, quantity: &str| {
        OrderEventAny::Filled(build_order_filled(
            reduce_order.trader_id(),
            reduce_order.strategy_id(),
            instrument.id(),
            reduce_order.client_order_id(),
            VenueOrderId::from("V-O-REDUCE"),
            account_id,
            TradeId::from(trade_id),
            OrderSide::Sell,
            OrderType::Market,
            Quantity::from(quantity),
            Price::from("0.500"),
            Currency::USDC(),
            LiquiditySide::Taker,
            None,
            None,
        ))
    };

    {
        let mut engine = engine.borrow_mut();
        engine.process(&TestOrderEventStubs::submitted(&reduce_order, account_id));
        engine.process(&TestOrderEventStubs::accepted(
            &reduce_order,
            account_id,
            VenueOrderId::from("V-O-REDUCE"),
        ));
        engine.process(&reduce_fill("T-REDUCE-1", "2.00"));
    }

    let external = netting_position(&engine, &instrument, StrategyId::external().as_str()).unwrap();
    let pre_settlement_qty = external.quantity;
    publish_contract_expired(&instrument, "1.000");
    let settled = netting_position(&engine, &instrument, StrategyId::external().as_str()).unwrap();
    let (received, handler) = capture_position_events();

    engine
        .borrow_mut()
        .process(&reduce_fill("T-REDUCE-2", "4.00"));
    msgbus::unsubscribe_position_events("events.position.*".into(), &handler);

    let position = netting_position(&engine, &instrument, StrategyId::external().as_str()).unwrap();
    let engine = engine.borrow();
    let cache = engine.cache().borrow();
    let order = cache.order(&reduce_order.client_order_id()).unwrap();

    assert_eq!(pre_settlement_qty, Quantity::from("8.00"));
    assert!(received.borrow().is_empty());
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), Quantity::from("6.00"));
    assert!(position.is_settled());
    assert_eq!(position.quantity, Quantity::from("0.00"));
    assert_eq!(position.realized_pnl, settled.realized_pnl);
}

#[rstest]
fn test_fill_void_after_settlement_updates_order_without_position_change() {
    let (engine, instrument) = binary_settlement_engine(true);
    let order = fill_binary_order(
        &engine,
        &instrument,
        "S-001",
        "O-001",
        OrderSide::Buy,
        "10.00",
        "0.400",
        100,
    );
    publish_contract_expired(&instrument, "1.000");
    let settled = netting_position(&engine, &instrument, "S-001").unwrap();
    let (received, handler) = capture_position_events();

    let voided = OrderEventAny::FillVoided(
        OrderFillVoidedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(instrument.id())
            .client_order_id(order.client_order_id())
            .venue_order_id(VenueOrderId::from("V-O-001"))
            .account_id(AccountId::test_default())
            .trade_id(TradeId::from("T-O-001"))
            .voided_qty(Quantity::from("4.00"))
            .order_side(OrderSide::Buy)
            .order_type(OrderType::Market)
            .last_px(Price::from("0.400"))
            .currency(Currency::USDC())
            .liquidity_side(LiquiditySide::Taker)
            .build(),
    );
    engine.borrow_mut().process(&voided);
    msgbus::unsubscribe_position_events("events.position.*".into(), &handler);

    let position = netting_position(&engine, &instrument, "S-001").unwrap();
    let engine = engine.borrow();
    let cache = engine.cache().borrow();
    let order = cache.order(&order.client_order_id()).unwrap();

    assert!(received.borrow().is_empty());
    assert_eq!(order.status(), OrderStatus::Voided);
    assert_eq!(order.voided_qty(), Quantity::from("4.00"));
    assert_eq!(order.filled_qty(), Quantity::from("6.00"));
    assert!(position.is_settled());
    assert!(position.fill_voids.is_empty());
    assert_eq!(position.buy_qty, Quantity::from("10.00"));
    assert_eq!(position.realized_pnl, settled.realized_pnl);
}

#[rstest]
#[case::end_of_session(InstrumentCloseType::EndOfSession, true)]
#[case::unsubscribed(InstrumentCloseType::ContractExpired, false)]
fn test_instrument_close_outside_settlement_scope_leaves_position_open(
    #[case] close_type: InstrumentCloseType,
    #[case] subscribe: bool,
) {
    let (engine, instrument) = binary_settlement_engine(subscribe);
    fill_binary_order(
        &engine,
        &instrument,
        "S-001",
        "O-001",
        OrderSide::Buy,
        "10.00",
        "0.400",
        100,
    );
    let (received, handler) = capture_position_events();

    let close = InstrumentClose::new(
        instrument.id(),
        Price::from("1.000"),
        close_type,
        UnixNanos::from(300),
        UnixNanos::from(301),
    );
    msgbus::publish_any(
        switchboard::get_instrument_close_topic(instrument.id()),
        &close,
    );
    msgbus::unsubscribe_position_events("events.position.*".into(), &handler);

    let position = netting_position(&engine, &instrument, "S-001").unwrap();
    let engine = engine.borrow();
    let cache = engine.cache().borrow();

    assert!(received.borrow().is_empty());
    assert!(position.is_open());
    assert!(!position.is_settled());
    assert_eq!(position.quantity, Quantity::from("10.00"));
    assert_eq!(cache.instrument_close(&instrument.id()), None);
}

#[rstest]
fn test_instrument_close_ignores_non_binary_instrument() {
    let (engine, _) = binary_settlement_engine(false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    engine
        .borrow()
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    ExecutionEngine::subscribe_venue_instrument_closes(&engine, instrument.id().venue);
    fill_binary_order(
        &engine,
        &instrument,
        "S-001",
        "O-001",
        OrderSide::Buy,
        "100000",
        "1.00000",
        100,
    );
    let (received, handler) = capture_position_events();

    publish_contract_expired(&instrument, "1.00000");
    msgbus::unsubscribe_position_events("events.position.*".into(), &handler);

    let position = netting_position(&engine, &instrument, "S-001").unwrap();
    let engine = engine.borrow();
    let cache = engine.cache().borrow();

    assert!(received.borrow().is_empty());
    assert!(position.is_open());
    assert_eq!(position.quantity, Quantity::from("100000"));
    assert_eq!(cache.instrument_close(&instrument.id()), None);
}

#[rstest]
fn test_cached_close_without_settlement_subscription_leaves_fills_applied() {
    let (engine, instrument) = binary_settlement_engine(false);

    let close = InstrumentClose::new(
        instrument.id(),
        Price::from("1.000"),
        InstrumentCloseType::ContractExpired,
        UnixNanos::from(300),
        UnixNanos::from(301),
    );
    engine
        .borrow()
        .cache()
        .borrow_mut()
        .add_instrument_close(close)
        .unwrap();
    let (received, handler) = capture_position_events();

    fill_binary_order(
        &engine,
        &instrument,
        "S-001",
        "O-001",
        OrderSide::Buy,
        "10.00",
        "0.400",
        100,
    );
    msgbus::unsubscribe_position_events("events.position.*".into(), &handler);

    let position = netting_position(&engine, &instrument, "S-001").unwrap();

    assert_eq!(received.borrow().len(), 1);
    assert!(matches!(
        received.borrow()[0],
        PositionEvent::PositionOpened(_)
    ));
    assert!(position.is_open());
    assert_eq!(position.quantity, Quantity::from("10.00"));
}

#[rstest]
fn test_deregister_client_removes_client(
    mut execution_engine: ExecutionEngine,
    stub_client: StubExecutionClient,
) {
    let client_id = stub_client.client_id();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    assert!(
        execution_engine.get_client(&client_id).is_some(),
        "Client should be registered initially"
    );

    let result = execution_engine.deregister_client(client_id);

    assert!(
        result.is_ok(),
        "Failed to deregister client: {:?}",
        result.err()
    );
    assert!(
        execution_engine.get_client(&client_id).is_none(),
        "Client should be removed after deregistration"
    );
}

#[rstest]
fn test_deregister_default_client_allows_replacement(mut execution_engine: ExecutionEngine) {
    let original_id = ClientId::from("ORIGINAL");
    let original = StubExecutionClient::new(
        original_id,
        AccountId::from("ORIGINAL-ACCOUNT"),
        Venue::from("ORIGINAL"),
        OmsType::Netting,
        None,
    );
    execution_engine.register_default_client(Box::new(original));
    execution_engine.deregister_client(original_id).unwrap();
    let replacement_id = ClientId::from("REPLACEMENT");
    let replacement = StubExecutionClient::new(
        replacement_id,
        AccountId::from("REPLACEMENT-ACCOUNT"),
        Venue::from("REPLACEMENT"),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(replacement))
        .unwrap();
    execution_engine.set_default_client(replacement_id).unwrap();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim().id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let clients = execution_engine.get_clients_for_orders(&[order]);

    assert!(execution_engine.get_client(&original_id).is_none());
    assert!(execution_engine.get_client(&replacement_id).is_some());
    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0].client_id(), replacement_id);
}

#[rstest]
fn test_deregister_non_default_client_preserves_default(mut execution_engine: ExecutionEngine) {
    let default_id = ClientId::from("DEFAULT");
    let default = StubExecutionClient::new(
        default_id,
        AccountId::from("DEFAULT-ACCOUNT"),
        Venue::from("DEFAULT"),
        OmsType::Netting,
        None,
    );
    execution_engine.register_default_client(Box::new(default));
    let other_id = ClientId::from("OTHER");
    let other = StubExecutionClient::new(
        other_id,
        AccountId::from("OTHER-ACCOUNT"),
        Venue::from("OTHER"),
        OmsType::Netting,
        None,
    );
    execution_engine.register_client(Box::new(other)).unwrap();
    execution_engine.deregister_client(other_id).unwrap();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim().id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let clients = execution_engine.get_clients_for_orders(&[order]);

    assert!(execution_engine.get_client(&default_id).is_some());
    assert!(execution_engine.get_client(&other_id).is_none());
    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0].client_id(), default_id);
}

#[rstest]
#[case::default_first(false)]
#[case::default_last(true)]
fn test_client_accounts_follow_client_registration(
    mut execution_engine: ExecutionEngine,
    #[case] default_last: bool,
) {
    let venue = Venue::from("SIM");
    let alpha_id = ClientId::from("ALPHA");
    let bravo_id = ClientId::from("BRAVO");
    let alpha_account_id = AccountId::from("SIM-001");
    let bravo_account_id = AccountId::from("SIM-002");
    let alpha = StubExecutionClient::new(alpha_id, alpha_account_id, venue, OmsType::Netting, None);
    let bravo = StubExecutionClient::new(bravo_id, bravo_account_id, venue, OmsType::Netting, None);

    if default_last {
        execution_engine.register_client(Box::new(alpha)).unwrap();
        execution_engine.register_default_client(Box::new(bravo));
    } else {
        execution_engine.register_default_client(Box::new(bravo));
        execution_engine.register_client(Box::new(alpha)).unwrap();
    }

    let duplicate_account_id = AccountId::from("SIM-009");

    let duplicate = StubExecutionClient::new(
        alpha_id,
        duplicate_account_id,
        venue,
        OmsType::Netting,
        None,
    );
    let duplicate_result = execution_engine.register_client(Box::new(duplicate));

    let resolve = |engine: &ExecutionEngine| {
        let cache = engine.cache().borrow();
        (
            cache.account_id_for_client(&alpha_id).copied(),
            cache.account_id_for_client(&bravo_id).copied(),
        )
    };

    let registered = resolve(&execution_engine);
    execution_engine.reset();
    let after_reset = resolve(&execution_engine);
    execution_engine.deregister_client(alpha_id).unwrap();
    let after_deregister = resolve(&execution_engine);

    assert_eq!(
        duplicate_result.unwrap_err().to_string(),
        "Client already registered with ID ALPHA"
    );
    assert_eq!(registered, (Some(alpha_account_id), Some(bravo_account_id)));
    assert_eq!(
        after_reset,
        (Some(alpha_account_id), Some(bravo_account_id))
    );
    assert_eq!(after_deregister, (None, Some(bravo_account_id)));
}

#[rstest]
fn test_client_routes_follow_client_routing(
    mut execution_engine: ExecutionEngine,
    #[values(false, true)] register_default: bool,
) {
    let sim = Venue::from("SIM");
    let xnas = Venue::from("XNAS");
    let alpha_id = ClientId::from("ALPHA");
    let bravo_id = ClientId::from("BRAVO");

    let alpha = StubExecutionClient::new(
        alpha_id,
        AccountId::from("SIM-001"),
        sim,
        OmsType::Netting,
        None,
    );

    let bravo = StubExecutionClient::new(
        bravo_id,
        AccountId::from("SIM-002"),
        sim,
        OmsType::Netting,
        None,
    );
    execution_engine.register_client(Box::new(alpha)).unwrap();

    if register_default {
        execution_engine.register_default_client(Box::new(bravo));
    } else {
        execution_engine.register_client(Box::new(bravo)).unwrap();
        execution_engine.set_default_client(bravo_id).unwrap();
    }

    execution_engine
        .register_venue_routing(alpha_id, sim)
        .unwrap();

    let resolve = |engine: &ExecutionEngine| {
        let cache = engine.cache().borrow();
        (
            cache.client_id_for_venue(&sim).copied(),
            cache.client_id_for_venue(&xnas).copied(),
        )
    };

    let routed = resolve(&execution_engine);
    let reroute_result = execution_engine.register_venue_routing(bravo_id, sim);
    let redefault_result = execution_engine.set_default_client(alpha_id);
    let after_rejected = resolve(&execution_engine);
    execution_engine.reset();
    let after_reset = resolve(&execution_engine);
    execution_engine.deregister_client(alpha_id).unwrap();
    let after_route_deregister = resolve(&execution_engine);
    execution_engine.deregister_client(bravo_id).unwrap();
    let after_default_deregister = resolve(&execution_engine);

    assert_eq!(routed, (Some(alpha_id), Some(bravo_id)));
    assert_eq!(
        reroute_result.unwrap_err().to_string(),
        "Venue SIM already routed to ALPHA, cannot re-route to BRAVO"
    );
    assert_eq!(
        redefault_result.unwrap_err().to_string(),
        "default client already registered"
    );
    assert_eq!(after_rejected, (Some(alpha_id), Some(bravo_id)));
    assert_eq!(after_reset, (Some(alpha_id), Some(bravo_id)));
    assert_eq!(after_route_deregister, (Some(bravo_id), Some(bravo_id)));
    assert_eq!(after_default_deregister, (None, None));
}

#[rstest]
fn test_check_connected_when_client_connected_returns_true(mut execution_engine: ExecutionEngine) {
    let mut stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::from("TEST-ACCOUNT"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );

    // Start the client before registering to ensure is_connected = true
    stub_client.start().unwrap();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let is_connected = execution_engine.check_connected();

    assert!(is_connected, "Should return true when client is connected");
}

#[rstest]
fn test_check_connected_when_client_disconnected_returns_false(
    mut execution_engine: ExecutionEngine,
) {
    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::from("TEST-ACCOUNT"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );

    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let is_connected = execution_engine.check_connected();

    assert!(
        !is_connected,
        "Should return false when client is disconnected"
    );
}

#[rstest]
fn test_check_disconnected_when_client_disconnected_returns_true(
    mut execution_engine: ExecutionEngine,
) {
    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::from("TEST-ACCOUNT"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );

    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let is_disconnected = execution_engine.check_disconnected();

    assert!(
        is_disconnected,
        "Should return true when client is disconnected"
    );
}

#[rstest]
fn test_check_integrity_returns_true(execution_engine: ExecutionEngine) {
    let integrity_check = execution_engine.check_integrity();

    assert!(
        integrity_check,
        "Integrity check should pass for new execution engine"
    );
}

#[rstest]
fn test_execution_engine_with_config_initializes_correctly(
    execution_engine_with_config: ExecutionEngine,
) {
    let integrity_check = execution_engine_with_config.check_integrity();
    assert!(integrity_check);
}

#[rstest]
fn test_set_position_id_counts_updates_correctly(mut execution_engine: ExecutionEngine) {
    let instrument = audusd_sim();
    let position = stub_position_long(instrument);
    let strategy_id = position.strategy_id;

    execution_engine
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    execution_engine.set_position_id_counts();

    let actual_count = execution_engine.position_id_count(strategy_id);
    assert_eq!(
        actual_count, 1,
        "Expected position ID count to be 1 for strategy_id {strategy_id:?}, but got {actual_count}"
    );
}

#[rstest]
fn test_execution_engine_default_config_initializes_correctly(execution_engine: ExecutionEngine) {
    let integrity_check = execution_engine.check_integrity();
    assert!(integrity_check);
}

#[rstest]
fn test_external_client_command_publishes_to_client_topic_and_skips_local_routing() {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let external_client_id = ClientId::from("EXTERNAL");
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        external_clients: Some(vec![external_client_id]),
        ..Default::default()
    };
    let execution_engine = ExecutionEngine::new(clock, cache, Some(config));
    let topic = format!("commands.trading.{external_client_id}");
    let pattern: msgbus::MStr<msgbus::Pattern> = topic.as_str().into();
    let (handler, saver) = get_any_saving_handler::<TradingCommand>(None);
    msgbus::subscribe_any(pattern, handler.clone(), None);

    let command = CancelAllOrders::new(
        TraderId::test_default(),
        Some(external_client_id),
        StrategyId::test_default(),
        audusd_sim().id(),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );
    execution_engine.execute(TradingCommand::CancelAllOrders(command.clone()));

    msgbus::unsubscribe_any(pattern, &handler);

    let captured = saver.get_messages();
    assert_eq!(execution_engine.command_count(), 1);
    assert_eq!(captured.len(), 1);
    assert_eq!(
        captured[0],
        TradingCommand::CancelAllOrders(command),
        "external client command should publish to the client command topic",
    );
}

#[rstest]
fn test_external_client_submit_order_publishes_only_while_eligible() {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let instrument = audusd_sim();
    let external_client_id = ClientId::from("EXTERNAL");
    let mut execution_engine = ExecutionEngine::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::new(RefCell::new(Cache::default())),
        Some(ExecutionEngineConfig {
            external_clients: Some(vec![external_client_id]),
            ..Default::default()
        }),
    );
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(1))
        .reduce_only(true)
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(external_client_id), true)
        .unwrap();
    let command = SubmitOrder::new(
        order.trader_id(),
        Some(external_client_id),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.init_event().clone(),
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    let topic = format!("commands.trading.{external_client_id}");
    let pattern: msgbus::MStr<msgbus::Pattern> = topic.as_str().into();
    let (handler, saver) = get_any_saving_handler::<TradingCommand>(None);
    msgbus::subscribe_any(pattern, handler.clone(), None);

    execution_engine.execute(TradingCommand::SubmitOrder(command.clone()));
    execution_engine.process(&TestOrderEventStubs::submitted(
        &order,
        AccountId::test_default(),
    ));
    execution_engine.execute(TradingCommand::SubmitOrder(command.clone()));

    msgbus::unsubscribe_any(pattern, &handler);
    let captured = saver.get_messages();
    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(captured.as_slice(), &[TradingCommand::SubmitOrder(command)]);
    assert_eq!(cached_order.status(), OrderStatus::Submitted);
}

#[rstest]
fn test_cancel_all_orders_fans_out_with_one_resolved_client_and_shared_lineage() {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let instrument_id = audusd_sim().id();
    let selected_client_id = ClientId::from("SELECTED");
    let selected_account_id = AccountId::from("SELECTED-ACCOUNT");
    let other_client_id = ClientId::from("OTHER");
    let selected_client = StubExecutionClient::new(
        selected_client_id,
        selected_account_id,
        instrument_id.venue,
        OmsType::Netting,
        None,
    );
    let selected_cancel_all = selected_client.cancel_all_commands();
    let other_client = StubExecutionClient::new(
        other_client_id,
        AccountId::from("OTHER-ACCOUNT"),
        Venue::from("OTHER"),
        OmsType::Netting,
        None,
    );
    let other_cancel_all = other_client.cancel_all_commands();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut execution_engine = ExecutionEngine::new(clock, Rc::clone(&cache), None);
    execution_engine
        .register_client(Box::new(selected_client))
        .unwrap();
    execution_engine
        .register_venue_routing(selected_client_id, instrument_id.venue)
        .unwrap();
    execution_engine.register_default_client(Box::new(other_client));

    let (emulator_handler, emulator_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
        get_typed_into_message_saving_handler(Some(Ustr::from("OrderEmulator.execute")));
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::order_emulator_execute(),
        emulator_handler,
    );
    let exec_algorithm_id = ExecAlgorithmId::from("ALGO-001");
    let algorithm_endpoint = format!("{exec_algorithm_id}.execute");
    let (algorithm_handler, algorithm_messages) =
        get_any_saving_handler::<TradingCommand>(Some(Ustr::from("ALGO-001.execute")));
    msgbus::register_any(algorithm_endpoint.into(), algorithm_handler);

    let selected_emulated_id = ClientOrderId::from("O-EMULATED-SELECTED");
    let selected_emulated = OrderTestBuilder::new(OrderType::StopMarket)
        .strategy_id(StrategyId::from("SIBLING-EMULATED"))
        .instrument_id(instrument_id)
        .client_order_id(selected_emulated_id)
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1.10000"))
        .quantity(Quantity::from(1))
        .emulation_trigger(TriggerType::BidAsk)
        .build();
    let selected_algorithm_id = ClientOrderId::from("O-ALGORITHM-SELECTED");
    let selected_algorithm = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(StrategyId::from("SIBLING-ALGORITHM"))
        .instrument_id(instrument_id)
        .client_order_id(selected_algorithm_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(selected_algorithm_id)
        .build();
    let selected_sell_algorithm_id = ClientOrderId::from("O-ALGORITHM-SELECTED-SELL");
    let selected_sell_algorithm = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(StrategyId::from("SIBLING-ALGORITHM-SELL"))
        .instrument_id(instrument_id)
        .client_order_id(selected_sell_algorithm_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(1))
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(selected_sell_algorithm_id)
        .build();
    let selected_accepted_algorithm_id = ClientOrderId::from("O-ALGORITHM-SELECTED-ACCEPTED");
    let mut selected_accepted_algorithm = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(StrategyId::from("SIBLING-ALGORITHM-ACCEPTED"))
        .instrument_id(instrument_id)
        .client_order_id(selected_accepted_algorithm_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(selected_accepted_algorithm_id)
        .build();
    selected_accepted_algorithm
        .apply(TestOrderEventStubs::submitted(
            &selected_accepted_algorithm,
            selected_account_id,
        ))
        .unwrap();
    selected_accepted_algorithm
        .apply(TestOrderEventStubs::accepted(
            &selected_accepted_algorithm,
            selected_account_id,
            VenueOrderId::from("V-ALGORITHM-SELECTED-ACCEPTED"),
        ))
        .unwrap();
    let other_algorithm_id = ClientOrderId::from("O-ALGORITHM-OTHER");
    let other_algorithm = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(StrategyId::from("OTHER-ALGORITHM"))
        .instrument_id(instrument_id)
        .client_order_id(other_algorithm_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(other_algorithm_id)
        .build();
    {
        let mut cache = cache.borrow_mut();
        cache
            .add_order(selected_emulated, None, None, true)
            .unwrap();
        cache
            .add_order(selected_algorithm, None, None, true)
            .unwrap();
        cache
            .add_order(
                selected_sell_algorithm,
                None,
                Some(selected_client_id),
                true,
            )
            .unwrap();
        cache
            .add_order(
                selected_accepted_algorithm,
                None,
                Some(selected_client_id),
                true,
            )
            .unwrap();
        cache
            .add_order(other_algorithm, None, Some(other_client_id), true)
            .unwrap();
        cache.build_index();
    }

    let params = Params::new(
        [(
            "routing_hint".to_string(),
            Value::String("cancel_all".to_string()),
        )]
        .into(),
    );
    let command_id = UUID4::new();
    let correlation_id = UUID4::new();
    execution_engine.execute(TradingCommand::CancelAllOrders(CancelAllOrders::new(
        TraderId::test_default(),
        None,
        StrategyId::from("CALLER-001"),
        instrument_id,
        Some(OrderSide::Buy),
        command_id,
        UnixNanos::default(),
        Some(params.clone()),
        Some(correlation_id),
        None,
    )));

    let selected_cancel_all = selected_cancel_all.borrow();
    assert_eq!(selected_cancel_all.len(), 1);
    assert!(other_cancel_all.borrow().is_empty());
    let venue_command = &selected_cancel_all[0];
    let emulator_messages = emulator_messages.get_messages();
    let Some(TradingCommand::CancelAllOrders(emulator_command)) = emulator_messages.first() else {
        panic!("Expected an emulator CancelAllOrders command, was {emulator_messages:?}");
    };
    let algorithm_messages = algorithm_messages.get_messages();
    let Some(TradingCommand::CancelOrder(algorithm_command)) = algorithm_messages.first() else {
        panic!("Expected an algorithm CancelOrder command, was {algorithm_messages:?}");
    };

    assert_eq!(emulator_messages.len(), 1);
    assert_eq!(algorithm_messages.len(), 1);
    for child in [venue_command, emulator_command] {
        assert_eq!(child.client_id, Some(selected_client_id));
        assert_eq!(child.instrument_id, instrument_id);
        assert_eq!(child.order_side, Some(OrderSide::Buy));
        assert_eq!(child.params.as_ref(), Some(&params));
        assert_eq!(child.correlation_id, Some(correlation_id));
        assert_eq!(child.causation_id, Some(command_id));
        assert_ne!(child.command_id, command_id);
    }
    assert_ne!(venue_command.command_id, emulator_command.command_id);
    assert_eq!(algorithm_command.client_id, Some(selected_client_id));
    assert_eq!(
        algorithm_command.strategy_id,
        StrategyId::from("SIBLING-ALGORITHM")
    );
    assert_eq!(algorithm_command.client_order_id, selected_algorithm_id);
    assert_eq!(algorithm_command.params.as_ref(), Some(&params));
    assert_eq!(algorithm_command.correlation_id, Some(correlation_id));
    assert_eq!(algorithm_command.causation_id, Some(command_id));
    assert_ne!(algorithm_command.command_id, command_id);
    assert_ne!(algorithm_command.command_id, venue_command.command_id);
    assert_ne!(algorithm_command.command_id, emulator_command.command_id);
    let cache = cache.borrow();
    assert_eq!(
        cache.client_id(&selected_emulated_id),
        Some(&selected_client_id)
    );
    assert_eq!(
        cache.client_id(&selected_algorithm_id),
        Some(&selected_client_id)
    );
    assert_eq!(cache.client_id(&other_algorithm_id), Some(&other_client_id));
}

#[rstest]
fn test_batch_modify_orders_routes_to_client_batch_modify_orders(
    mut execution_engine: ExecutionEngine,
) {
    let client = StubExecutionClient::new(
        ClientId::from("MODIFY-CLIENT"),
        AccountId::from("MODIFY-ACCOUNT"),
        audusd_sim().id().venue,
        OmsType::Netting,
        None,
    );
    let modified_order_ids = client.modified_order_ids();
    execution_engine.register_client(Box::new(client)).unwrap();

    let instrument_id = audusd_sim().id();
    let order1 = ClientOrderId::from("O-BATCH-EXEC-001");
    let order2 = ClientOrderId::from("O-BATCH-EXEC-002");
    let ts_init = UnixNanos::default();
    let command = BatchModifyOrders::new(
        TraderId::test_default(),
        Some(ClientId::from("MODIFY-CLIENT")),
        StrategyId::test_default(),
        instrument_id,
        vec![
            ModifyOrder::new(
                TraderId::test_default(),
                Some(ClientId::from("MODIFY-CLIENT")),
                StrategyId::test_default(),
                instrument_id,
                order1,
                None,
                Some(Quantity::from("10")),
                Some(Price::from("1.00010")),
                None,
                UUID4::new(),
                ts_init,
                None,
                None,
                None,
            ),
            ModifyOrder::new(
                TraderId::test_default(),
                Some(ClientId::from("MODIFY-CLIENT")),
                StrategyId::test_default(),
                instrument_id,
                order2,
                None,
                Some(Quantity::from("20")),
                Some(Price::from("1.00020")),
                None,
                UUID4::new(),
                ts_init,
                None,
                None,
                None,
            ),
        ],
        UUID4::new(),
        ts_init,
        None,
        None,
        None,
    );

    execution_engine.execute(TradingCommand::ModifyOrders(command));

    assert_eq!(modified_order_ids.borrow().as_slice(), &[order1, order2]);
}

#[rstest]
fn test_counters_increment_and_reset(mut execution_engine: ExecutionEngine) {
    assert_eq!(execution_engine.command_count(), 0);
    assert_eq!(execution_engine.event_count(), 0);
    assert_eq!(execution_engine.report_count(), 0);

    let instrument_id = audusd_sim().id();
    let command = CancelAllOrders::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        instrument_id,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None, // correlation_id
        None, // causation_id
    );
    execution_engine.execute(TradingCommand::CancelAllOrders(command));

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .build();
    let event = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&event);

    let report = create_order_status_report(
        Some(ClientOrderId::from("O-001")),
        VenueOrderId::from("V-001"),
        instrument_id,
        OrderStatus::Accepted,
        Quantity::from(1),
        Quantity::from(0),
    );
    execution_engine.reconcile_execution_report(&ExecutionReport::Order(Box::new(report)));

    assert_eq!(execution_engine.command_count(), 1);
    assert_eq!(execution_engine.event_count(), 1);
    assert_eq!(execution_engine.report_count(), 1);

    execution_engine.reset();

    assert_eq!(execution_engine.command_count(), 0);
    assert_eq!(execution_engine.event_count(), 0);
    assert_eq!(execution_engine.report_count(), 0);
}

#[rstest]
fn test_submit_order_denied_with_custom_position_id_under_netting(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::from("TEST-ACCOUNT"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .build();

    let custom_position_id = PositionId::new(format!("{}-GRID", instrument.id));

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            order.clone(),
            Some(custom_position_id),
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();

    let submit_order = SubmitOrder {
        trader_id,
        strategy_id,
        instrument_id: instrument.id,
        client_order_id: order.client_order_id(),
        order_init: order.init_event().clone(),
        position_id: Some(custom_position_id),
        params: None,
        client_id: Some(ClientId::from("STUB")),
        exec_algorithm_id: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let cache = execution_engine.cache().borrow();
    let cached_order = cache
        .order(&order.client_order_id())
        .expect("Order should be cached");

    assert_eq!(cached_order.status(), OrderStatus::Denied);
    if let OrderEventAny::Denied(denied) = cached_order.last_event() {
        assert!(
            denied.reason.starts_with("INVALID_POSITION_ID:"),
            "Expected INVALID_POSITION_ID, was {}",
            denied.reason,
        );
        assert!(
            denied.reason.contains("not valid for NETTING OMS"),
            "Expected NETTING OMS detail, was {}",
            denied.reason,
        );
    } else {
        panic!("Expected OrderDenied event");
    }
}

#[rstest]
fn test_submit_order_list_denied_with_custom_position_id_under_netting(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::from("TEST-ACCOUNT"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let entry = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-002-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let stop_loss = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-002-002-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from_str("0.50000").unwrap())
        .build();

    let take_profit = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-002-003-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("1.00000").unwrap())
        .build();

    let orders = [entry.clone(), stop_loss.clone(), take_profit.clone()];
    let custom_position_id = PositionId::new(format!("{}-GRID", instrument.id));

    for order in &orders {
        execution_engine
            .cache()
            .borrow_mut()
            .add_order(
                order.clone(),
                Some(custom_position_id),
                Some(ClientId::from("STUB")),
                true,
            )
            .unwrap();
    }

    let order_list = OrderList::new(
        OrderListId::from("L-001"),
        instrument.id,
        strategy_id,
        vec![
            entry.client_order_id(),
            stop_loss.client_order_id(),
            take_profit.client_order_id(),
        ],
        UnixNanos::default(),
    );

    let submit_order_list = SubmitOrderList {
        trader_id,
        client_id: Some(ClientId::from("STUB")),
        strategy_id,
        instrument_id: instrument.id,
        order_list,
        order_inits: orders.iter().map(|o| o.init_event().clone()).collect(),
        exec_algorithm_id: None,
        position_id: Some(custom_position_id),
        params: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::SubmitOrderList(submit_order_list));

    let cache = execution_engine.cache().borrow();
    for order in &orders {
        let cached = cache
            .order(&order.client_order_id())
            .expect("Order should be cached");
        assert_eq!(cached.status(), OrderStatus::Denied);
        if let OrderEventAny::Denied(denied) = cached.last_event() {
            assert!(
                denied.reason.starts_with("INVALID_POSITION_ID:"),
                "Expected INVALID_POSITION_ID, was {}",
                denied.reason,
            );
            assert!(
                denied.reason.contains("not valid for NETTING OMS"),
                "Expected NETTING OMS detail, was {}",
                denied.reason,
            );
        } else {
            panic!("Expected OrderDenied event");
        }
    }
}

#[rstest]
#[case(OmsType::Netting)]
#[case(OmsType::Hedging)]
fn test_submit_order_list_denies_mixed_instruments_with_position_id_regardless_of_oms(
    mut execution_engine: ExecutionEngine,
    #[case] oms_type: OmsType,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument_a = audusd_sim();
    let instrument_b = gbpusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::from("TEST-ACCOUNT"),
        Venue::test_default(),
        oms_type,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.add_instrument(instrument_a.clone().into()).unwrap();
        cache.add_instrument(instrument_b.clone().into()).unwrap();
    }

    let order_a = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_a.id)
        .client_order_id(ClientOrderId::from("O-MIXED-POS-001"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let order_b = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_b.id)
        .client_order_id(ClientOrderId::from("O-MIXED-POS-002"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let orders = [order_a.clone(), order_b.clone()];
    let position_id = PositionId::new(format!("{}-LEGACY", instrument_a.id));

    for order in &orders {
        execution_engine
            .cache()
            .borrow_mut()
            .add_order(
                order.clone(),
                Some(position_id),
                Some(ClientId::from("STUB")),
                true,
            )
            .unwrap();
    }

    let order_list = OrderList::new(
        OrderListId::from("L-MIXED-POS"),
        instrument_a.id,
        strategy_id,
        vec![order_a.client_order_id(), order_b.client_order_id()],
        UnixNanos::default(),
    );

    let submit_order_list = SubmitOrderList {
        trader_id,
        client_id: Some(ClientId::from("STUB")),
        strategy_id,
        instrument_id: instrument_a.id,
        order_list,
        order_inits: orders.iter().map(|o| o.init_event().clone()).collect(),
        exec_algorithm_id: None,
        position_id: Some(position_id),
        params: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::SubmitOrderList(submit_order_list));

    let cache = execution_engine.cache().borrow();
    for order in &orders {
        let cached = cache
            .order(&order.client_order_id())
            .expect("Order should be cached");
        assert_eq!(
            cached.status(),
            OrderStatus::Denied,
            "expected {} denied under OMS {oms_type:?}",
            order.client_order_id(),
        );

        if let OrderEventAny::Denied(denied) = cached.last_event() {
            assert!(
                denied.reason.starts_with("INVALID_POSITION_ID:"),
                "Expected INVALID_POSITION_ID, was {}",
                denied.reason,
            );
            assert!(
                denied.reason.contains("mixed-instrument order list"),
                "Expected mixed-instrument detail, was {}",
                denied.reason,
            );
        } else {
            panic!("Expected OrderDenied event");
        }
    }
}

#[rstest]
fn test_submit_order_list_mixed_instruments_routes_per_order_own_book(
    audusd_sim: CurrencyPair,
    gbpusd_sim: CurrencyPair,
) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: true,
        manage_own_order_books: true,
        ..Default::default()
    };
    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument_a: InstrumentAny = audusd_sim.into();
    let instrument_b: InstrumentAny = gbpusd_sim.into();

    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.add_instrument(instrument_a.clone()).unwrap();
        cache.add_instrument(instrument_b.clone()).unwrap();
    }

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let order_a = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_a.id())
        .client_order_id(ClientOrderId::from("O-OWN-BOOK-001"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("0.50000").unwrap())
        .build();

    let order_b = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_b.id())
        .client_order_id(ClientOrderId::from("O-OWN-BOOK-002"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("1.20000").unwrap())
        .build();

    let orders = [order_a.clone(), order_b.clone()];
    for order in &orders {
        execution_engine
            .cache()
            .borrow_mut()
            .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
            .unwrap();
    }

    let order_list = OrderList::new(
        OrderListId::from("L-OWN-BOOK"),
        instrument_a.id(),
        strategy_id,
        vec![order_a.client_order_id(), order_b.client_order_id()],
        UnixNanos::default(),
    );

    let submit_order_list = SubmitOrderList {
        trader_id,
        client_id: Some(ClientId::from("STUB")),
        strategy_id,
        instrument_id: instrument_a.id(),
        order_list,
        order_inits: orders.iter().map(|o| o.init_event().clone()).collect(),
        exec_algorithm_id: None,
        position_id: None,
        params: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::SubmitOrderList(submit_order_list));

    let cache = execution_engine.cache().borrow();
    let book_a = cache
        .try_own_order_book(&instrument_a.id())
        .expect("own book for instrument A should exist");
    let book_b = cache
        .try_own_order_book(&instrument_b.id())
        .expect("own book for instrument B should exist");

    assert_eq!(book_a.update_count, 1, "book A should have one update");
    assert_eq!(book_b.update_count, 1, "book B should have one update");
    assert_eq!(book_a.bids_as_map(None, None, None).len(), 1);
    assert_eq!(book_b.bids_as_map(None, None, None).len(), 1);
}

#[rstest]
fn test_submit_order_position_id_validation_uses_effective_oms(
    mut execution_engine: ExecutionEngine,
    #[values(OmsType::Netting, OmsType::Hedging)] client_oms: OmsType,
    #[values(
        None,
        Some(OmsType::Unspecified),
        Some(OmsType::Netting),
        Some(OmsType::Hedging)
    )]
    override_oms: Option<OmsType>,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::from("TEST-ACCOUNT"),
        Venue::test_default(),
        client_oms,
        None,
    );
    let submitted_order_ids = stub_client.submitted_order_ids();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    if let Some(oms) = override_oms {
        execution_engine.register_oms_type(strategy_id, oms);
    }

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .build();

    let custom_position_id = PositionId::new(format!("{}-GRID", instrument.id));

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            order.clone(),
            Some(custom_position_id),
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();

    let submit_order = SubmitOrder {
        trader_id,
        strategy_id,
        instrument_id: instrument.id,
        client_order_id: order.client_order_id(),
        order_init: order.init_event().clone(),
        position_id: Some(custom_position_id),
        params: None,
        client_id: Some(ClientId::from("STUB")),
        exec_algorithm_id: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let cache = execution_engine.cache().borrow();
    let cached_order = cache
        .order(&order.client_order_id())
        .expect("Order should be cached");

    let effective_oms = override_oms
        .filter(|oms| *oms != OmsType::Unspecified)
        .unwrap_or(client_oms);

    if effective_oms == OmsType::Netting {
        assert_eq!(cached_order.status(), OrderStatus::Denied);
        assert_eq!(submitted_order_ids.borrow().as_slice(), &[]);
    } else {
        assert_eq!(cached_order.status(), OrderStatus::Initialized);
        assert_eq!(
            submitted_order_ids.borrow().as_slice(),
            &[order.client_order_id()]
        );
    }
}

#[rstest]
fn test_submit_order_with_duplicate_client_order_id_handles_gracefully(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::from("TEST-ACCOUNT"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    let submitted_order_ids = stub_client.submitted_order_ids();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order.clone()));

    let order_submitted_event = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&order_submitted_event);
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    assert!(
        execution_engine
            .cache()
            .borrow()
            .order_exists(&order.client_order_id()),
        "Order should exist in cache"
    );

    let cache = execution_engine.cache().borrow();
    let cached_order = cache
        .order(&order.client_order_id())
        .expect("Order should be cached");

    assert_eq!(
        cached_order.status(),
        OrderStatus::Submitted,
        "Order should be in Submitted status"
    );
    assert_eq!(
        cached_order.client_order_id(),
        order.client_order_id(),
        "Cached order should have correct client order ID"
    );
    assert_eq!(
        submitted_order_ids.borrow().as_slice(),
        &[order.client_order_id()],
    );
}

#[rstest]
fn test_submit_order_list_with_terminal_leg_reconstructs_and_denies_missing_eligible_sibling(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();
    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    let submitted_order_ids = stub_client.submitted_order_ids();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let eligible = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-ELIGIBLE"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    let mut terminal = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-TERMINAL"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.10000"))
        .build();
    let denied = OrderDeniedSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(terminal.client_order_id())
        .reason("ALREADY_TERMINAL".into())
        .event_id(UUID4::new())
        .build();
    terminal.apply(OrderEventAny::Denied(denied)).unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(terminal.clone(), None, Some(ClientId::from("STUB")), false)
        .unwrap();

    let order_list = OrderList::new(
        OrderListId::from("L-STALE"),
        instrument.id,
        strategy_id,
        vec![eligible.client_order_id(), terminal.client_order_id()],
        UnixNanos::default(),
    );
    let command = SubmitOrderList {
        trader_id,
        client_id: Some(ClientId::from("STUB")),
        strategy_id,
        instrument_id: instrument.id,
        order_list,
        order_inits: vec![eligible.init_event().clone(), terminal.init_event().clone()],
        exec_algorithm_id: None,
        position_id: None,
        params: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::SubmitOrderList(command));

    let cache = execution_engine.cache().borrow();
    let eligible = cache.order(&eligible.client_order_id()).unwrap();
    let terminal = cache.order(&terminal.client_order_id()).unwrap();
    assert_eq!(eligible.status(), OrderStatus::Denied);
    let OrderEventAny::Denied(denied) = eligible.last_event() else {
        panic!("Expected eligible sibling to be denied");
    };
    assert_eq!(denied.reason, "ORDER_LIST_DENIED: L-STALE");
    assert_eq!(terminal.status(), OrderStatus::Denied);
    let OrderEventAny::Denied(denied) = terminal.last_event() else {
        panic!("Expected terminal order to retain its denial");
    };
    assert_eq!(denied.reason, "ALREADY_TERMINAL");
    assert!(submitted_order_ids.borrow().is_empty());
}

/// A later list that re-submits an order already dispatched to the execution client must not deny
/// that order or route it again, whether the list arrives before or after the client's
/// `OrderSubmitted` event and whether or not the list itself would pass validation (here the
/// custom position ID is invalid under NETTING). Only the fresh member is denied, and the
/// original order still completes its lifecycle from the client's later events.
#[rstest]
#[case::invalid_list_before_submitted(false, Some("invalid-netting-position"))]
#[case::invalid_list_after_submitted(true, Some("invalid-netting-position"))]
#[case::valid_list_before_submitted(false, None)]
fn test_submit_order_list_preserves_order_already_dispatched_to_client(
    mut execution_engine: ExecutionEngine,
    #[case] submitted_before_list: bool,
    #[case] list_position_id: Option<&str>,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let client_id = ClientId::from("STUB");
    let instrument = audusd_sim();
    let stub_client = StubExecutionClient::new(
        client_id,
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    let submitted_order_ids = stub_client.submitted_order_ids();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();

    let original = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-ORIGINAL"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(original.clone(), None, None, true)
        .unwrap();

    let submit_order = SubmitOrder::from_order(
        &original,
        trader_id,
        Some(client_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    assert_eq!(
        submitted_order_ids.borrow().as_slice(),
        &[original.client_order_id()],
    );
    assert_eq!(
        cached_order_or(&execution_engine, &original).status(),
        OrderStatus::Initialized,
    );

    if submitted_before_list {
        execution_engine.process(&TestOrderEventStubs::submitted(&original, account_id));
    }

    let fresh = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-FRESH"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.10000"))
        .build();
    let order_list = OrderList::new(
        OrderListId::from("L-LATER"),
        instrument.id,
        strategy_id,
        vec![original.client_order_id(), fresh.client_order_id()],
        UnixNanos::default(),
    );
    let submit_order_list = SubmitOrderList {
        trader_id,
        client_id: Some(client_id),
        strategy_id,
        instrument_id: instrument.id,
        order_list,
        order_inits: vec![original.init_event().clone(), fresh.init_event().clone()],
        exec_algorithm_id: None,
        position_id: list_position_id.map(PositionId::from),
        params: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };
    execution_engine.execute(TradingCommand::SubmitOrderList(submit_order_list));

    let (expected_original_status, expected_original_event_count) = if submitted_before_list {
        (OrderStatus::Submitted, 2)
    } else {
        (OrderStatus::Initialized, 1)
    };
    {
        let cache = execution_engine.cache().borrow();
        let cached_original = cache.order(&original.client_order_id()).unwrap();
        let cached_fresh = cache.order(&fresh.client_order_id()).unwrap();
        assert_eq!(cached_original.status(), expected_original_status);
        assert_eq!(cached_original.event_count(), expected_original_event_count);
        assert_eq!(cached_fresh.status(), OrderStatus::Denied);
        let OrderEventAny::Denied(denied) = cached_fresh.last_event() else {
            panic!("Expected fresh order to be denied");
        };
        assert_eq!(denied.reason, "ORDER_LIST_DENIED: L-LATER");
        assert_eq!(
            submitted_order_ids.borrow().as_slice(),
            &[original.client_order_id()],
        );
    }

    if !submitted_before_list {
        execution_engine.process(&TestOrderEventStubs::submitted(&original, account_id));
    }
    let venue_order_id = VenueOrderId::from("V-ORIGINAL");
    execution_engine.process(&TestOrderEventStubs::accepted(
        &original,
        account_id,
        venue_order_id,
    ));
    let fill = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &original),
        &instrument.clone().into(),
        Some(TradeId::new("T-ORIGINAL")),
        None,
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        Some(account_id),
    );
    execution_engine.process(&fill);

    let cache = execution_engine.cache().borrow();
    let cached_original = cache.order(&original.client_order_id()).unwrap();
    assert_eq!(cached_original.status(), OrderStatus::Filled);
    assert_eq!(cached_original.venue_order_id(), Some(venue_order_id));
    assert_eq!(cached_original.filled_qty(), Quantity::from(100_000));
    let position_id = PositionId::from(format!("{}-{strategy_id}", instrument.id));
    let position = cache.position(&position_id).unwrap();
    assert_eq!(position.side, PositionSide::Long);
    assert_eq!(position.quantity, Quantity::from(100_000));
    assert_eq!(cache.positions_open_count(None, None, None, None, None), 1);
    assert_eq!(
        submitted_order_ids.borrow().as_slice(),
        &[original.client_order_id()],
    );
}

#[rstest]
fn test_submit_order_skips_duplicate_before_submitted_event(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let client_id = ClientId::from("STUB");
    let instrument = audusd_sim();
    let stub_client = StubExecutionClient::new(
        client_id,
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    let submitted_order_ids = stub_client.submitted_order_ids();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, true)
        .unwrap();

    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(client_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order.clone()));
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    assert_eq!(
        cached_order_or(&execution_engine, &order).status(),
        OrderStatus::Initialized,
    );
    assert_eq!(
        submitted_order_ids.borrow().as_slice(),
        &[order.client_order_id()],
    );

    execution_engine.process(&TestOrderEventStubs::submitted(&order, account_id));

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(cached_order.status(), OrderStatus::Submitted);
    assert_eq!(cached_order.event_count(), 2);
}

#[rstest]
fn test_reset_allows_resubmission_before_first_status_event(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let client_id = ClientId::from("STUB");
    let instrument = audusd_sim();
    let stub_client = StubExecutionClient::new(
        client_id,
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    let submitted_order_ids = stub_client.submitted_order_ids();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, true)
        .unwrap();

    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(client_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order.clone()));

    {
        let cache = execution_engine.cache().borrow();
        let cached_order = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(cached_order.status(), OrderStatus::Initialized);
        assert_eq!(cached_order.event_count(), 1);
    }
    assert_eq!(
        submitted_order_ids.borrow().as_slice(),
        &[order.client_order_id()],
    );

    execution_engine.reset();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.into())
        .unwrap();
    execution_engine.execute(TradingCommand::SubmitOrder(SubmitOrder {
        command_id: UUID4::new(),
        ..submit_order
    }));

    assert_eq!(
        submitted_order_ids.borrow().as_slice(),
        &[order.client_order_id(), order.client_order_id()],
    );
    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(cached_order.status(), OrderStatus::Initialized);
    assert_eq!(cached_order.event_count(), 1);
}

/// Both members of a list dispatched to the client are recorded, so a later duplicate `SubmitOrder`
/// and a later list naming one of them are refused before the client's `OrderSubmitted` events
/// arrive, while those events still apply afterwards.
#[rstest]
fn test_submit_order_list_records_dispatch_for_every_member(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let client_id = ClientId::from("STUB");
    let instrument = audusd_sim();
    let stub_client = StubExecutionClient::new(
        client_id,
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    let submitted_order_ids = stub_client.submitted_order_ids();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let entry = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-ENTRY"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("0.90000"))
        .build();
    let take_profit = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-TAKE-PROFIT"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.10000"))
        .build();
    let first_list = OrderList::new(
        OrderListId::from("L-FIRST"),
        instrument.id,
        strategy_id,
        vec![entry.client_order_id(), take_profit.client_order_id()],
        UnixNanos::default(),
    );
    let submit_first_list = SubmitOrderList {
        trader_id,
        client_id: Some(client_id),
        strategy_id,
        instrument_id: instrument.id,
        order_list: first_list,
        order_inits: vec![entry.init_event().clone(), take_profit.init_event().clone()],
        exec_algorithm_id: None,
        position_id: None,
        params: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };
    execution_engine.execute(TradingCommand::SubmitOrderList(submit_first_list));

    assert_eq!(
        submitted_order_ids.borrow().as_slice(),
        &[entry.client_order_id(), take_profit.client_order_id()],
    );

    let submit_entry_again = SubmitOrder::from_order(
        &entry,
        trader_id,
        Some(client_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    execution_engine.execute(TradingCommand::SubmitOrder(submit_entry_again));

    let fresh = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-FRESH"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.20000"))
        .build();
    let later_list = OrderList::new(
        OrderListId::from("L-LATER"),
        instrument.id,
        strategy_id,
        vec![take_profit.client_order_id(), fresh.client_order_id()],
        UnixNanos::default(),
    );
    let submit_later_list = SubmitOrderList {
        trader_id,
        client_id: Some(client_id),
        strategy_id,
        instrument_id: instrument.id,
        order_list: later_list,
        order_inits: vec![take_profit.init_event().clone(), fresh.init_event().clone()],
        exec_algorithm_id: None,
        position_id: None,
        params: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };
    execution_engine.execute(TradingCommand::SubmitOrderList(submit_later_list));

    {
        let cache = execution_engine.cache().borrow();
        let cached_entry = cache.order(&entry.client_order_id()).unwrap();
        let cached_take_profit = cache.order(&take_profit.client_order_id()).unwrap();
        let cached_fresh = cache.order(&fresh.client_order_id()).unwrap();
        assert_eq!(cached_entry.status(), OrderStatus::Initialized);
        assert_eq!(cached_entry.event_count(), 1);
        assert_eq!(cached_take_profit.status(), OrderStatus::Initialized);
        assert_eq!(cached_take_profit.event_count(), 1);
        assert_eq!(cached_fresh.status(), OrderStatus::Denied);
        let OrderEventAny::Denied(denied) = cached_fresh.last_event() else {
            panic!("Expected fresh order to be denied");
        };
        assert_eq!(denied.reason, "ORDER_LIST_DENIED: L-LATER");
        assert_eq!(
            submitted_order_ids.borrow().as_slice(),
            &[entry.client_order_id(), take_profit.client_order_id()],
        );
    }

    execution_engine.process(&TestOrderEventStubs::submitted(&entry, account_id));
    execution_engine.process(&TestOrderEventStubs::submitted(&take_profit, account_id));

    let cache = execution_engine.cache().borrow();
    let cached_entry = cache.order(&entry.client_order_id()).unwrap();
    let cached_take_profit = cache.order(&take_profit.client_order_id()).unwrap();
    assert_eq!(cached_entry.status(), OrderStatus::Submitted);
    assert_eq!(cached_entry.event_count(), 2);
    assert_eq!(cached_take_profit.status(), OrderStatus::Submitted);
    assert_eq!(cached_take_profit.event_count(), 2);
}

/// An order dispatched to an external client is protected like one dispatched to a registered
/// client, so a later duplicate `SubmitOrder` is not republished and a later list
/// naming it denies only the fresh member.
#[rstest]
fn test_external_client_dispatch_preserves_order_in_later_submit_commands() {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let instrument = audusd_sim();
    let account_id = AccountId::test_default();
    let external_client_id = ClientId::from("EXTERNAL");
    let mut execution_engine = ExecutionEngine::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::new(RefCell::new(Cache::default())),
        Some(ExecutionEngineConfig {
            external_clients: Some(vec![external_client_id]),
            ..Default::default()
        }),
    );
    let original = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-ORIGINAL"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(original.clone(), None, Some(external_client_id), true)
        .unwrap();
    let submit_order = SubmitOrder::new(
        original.trader_id(),
        Some(external_client_id),
        original.strategy_id(),
        original.instrument_id(),
        original.client_order_id(),
        original.init_event().clone(),
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    let fresh = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-FRESH"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.10000"))
        .build();
    let order_list = OrderList::new(
        OrderListId::from("L-EXTERNAL"),
        instrument.id,
        original.strategy_id(),
        vec![original.client_order_id(), fresh.client_order_id()],
        UnixNanos::default(),
    );
    let submit_order_list = SubmitOrderList::new(
        original.trader_id(),
        Some(external_client_id),
        original.strategy_id(),
        order_list,
        vec![original.init_event().clone(), fresh.init_event().clone()],
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    let topic = format!("commands.trading.{external_client_id}");
    let pattern: msgbus::MStr<msgbus::Pattern> = topic.as_str().into();
    let (handler, saver) = get_any_saving_handler::<TradingCommand>(None);
    msgbus::subscribe_any(pattern, handler.clone(), None);

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order.clone()));
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order.clone()));
    execution_engine.execute(TradingCommand::SubmitOrderList(submit_order_list));

    msgbus::unsubscribe_any(pattern, &handler);
    let captured = saver.get_messages();
    {
        let cache = execution_engine.cache().borrow();
        let cached_original = cache.order(&original.client_order_id()).unwrap();
        let cached_fresh = cache.order(&fresh.client_order_id()).unwrap();
        assert_eq!(
            captured.as_slice(),
            &[TradingCommand::SubmitOrder(submit_order)]
        );
        assert_eq!(cached_original.status(), OrderStatus::Initialized);
        assert_eq!(cached_original.event_count(), 1);
        assert_eq!(cached_fresh.status(), OrderStatus::Denied);
        let OrderEventAny::Denied(denied) = cached_fresh.last_event() else {
            panic!("Expected fresh order to be denied");
        };
        assert_eq!(denied.reason, "ORDER_LIST_DENIED: L-EXTERNAL");
    }

    execution_engine.process(&TestOrderEventStubs::submitted(&original, account_id));

    let cache = execution_engine.cache().borrow();
    let cached_original = cache.order(&original.client_order_id()).unwrap();
    assert_eq!(cached_original.status(), OrderStatus::Submitted);
    assert_eq!(cached_original.event_count(), 2);
}

#[rstest]
fn test_submit_order_for_random_venue_logs(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );

    let submitted_order_ids = stub_client.submitted_order_ids();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();
    execution_engine
        .register_venue_routing(ClientId::from("STUB"), instrument.id.venue)
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(10))
        .build();
    let unknown_client_id = ClientId::from("RANDOM_VENUE");
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(unknown_client_id), true)
        .unwrap();
    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(unknown_client_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(cached_order.status(), OrderStatus::Denied);
    assert_eq!(cached_order.event_count(), 2);
    assert_eq!(
        cache.client_id(&order.client_order_id()).copied(),
        Some(unknown_client_id),
    );
    assert!(submitted_order_ids.borrow().is_empty());
}

#[rstest]
fn test_order_filled_with_unrecognized_strategy_id(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order_submitted_event = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&order_submitted_event);

    let different_strategy_id = StrategyId::from("RANDOM-001");
    let order_filled_event = build_order_filled(
        trader_id,
        different_strategy_id, // Different strategy ID from the order - this will cause panic
        instrument.id,
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("T-001"),
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        Some(Money::from("2 USD")),
    );
    // This should now log an error instead of panicking
    execution_engine.process(&OrderEventAny::Filled(order_filled_event));
    let cache = execution_engine.cache().borrow();
    let updated_order = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(
        updated_order.status(),
        OrderStatus::Submitted,
        "Order should remain SUBMITTED when filled event has mismatched strategy_id"
    );
}

#[rstest]
fn test_fill_with_foreign_instrument_is_rejected(mut execution_engine: ExecutionEngine) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let instrument_id = InstrumentId::from("GBP/USD.SIM");
    let account_id = AccountId::test_default();
    let strategy_id = StrategyId::test_default();
    let (position, order) = prepare_order_targeting_cached_position(
        &mut execution_engine,
        instrument_id,
        account_id,
        strategy_id,
        OrderSide::Buy,
        Quantity::from(1),
    );
    let position_events = Rc::new(RefCell::new(Vec::new()));
    let position_handler = TypedHandler::from({
        let position_events = position_events.clone();
        move |event: &PositionEvent| position_events.borrow_mut().push(event.clone())
    });
    let order_events = Rc::new(RefCell::new(Vec::new()));
    let order_handler = TypedHandler::from({
        let order_events = order_events.clone();
        move |event: &OrderEventAny| order_events.borrow_mut().push(event.clone())
    });
    let position_topic = switchboard::get_event_position_topic(position.strategy_id);
    let order_topic = switchboard::get_event_order_topic(order.strategy_id());
    msgbus::subscribe_position_events(position_topic.into(), position_handler.clone(), None);
    msgbus::subscribe_order_events(order_topic.into(), order_handler.clone(), None);

    let fill = TestOrderEventStubs::filled(
        &order,
        &execution_engine
            .cache()
            .borrow()
            .instrument(&instrument_id)
            .unwrap()
            .clone(),
        Some(TradeId::new("T-FOREIGN")),
        Some(position.id),
        None,
        None,
        None,
        None,
        None,
        Some(account_id),
    );
    execution_engine.process(&fill);
    msgbus::unsubscribe_position_events(position_topic.into(), &position_handler);
    msgbus::unsubscribe_order_events(order_topic.into(), &order_handler);

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&order.client_order_id()).unwrap();
    let cached_position = cache.position(&position.id).unwrap();
    assert!(order_events.borrow().is_empty());
    assert!(position_events.borrow().is_empty());
    assert_eq!(cached_order.status(), OrderStatus::Accepted);
    assert_eq!(cached_order.filled_qty(), Quantity::zero(0));
    assert_eq!(cached_position.quantity, position.quantity);
    assert_eq!(cached_position.trade_ids, position.trade_ids);
}

#[rstest]
fn test_fill_with_matching_position_identity_is_unchanged(mut execution_engine: ExecutionEngine) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let instrument_id = audusd_sim().id;
    let account_id = AccountId::test_default();
    let strategy_id = StrategyId::test_default();
    let (position, order) = prepare_order_targeting_cached_position(
        &mut execution_engine,
        instrument_id,
        account_id,
        strategy_id,
        OrderSide::Buy,
        Quantity::from(1),
    );
    let position_events = Rc::new(RefCell::new(Vec::new()));
    let position_handler = TypedHandler::from({
        let position_events = position_events.clone();
        move |event: &PositionEvent| position_events.borrow_mut().push(event.clone())
    });
    let order_events = Rc::new(RefCell::new(Vec::new()));
    let order_handler = TypedHandler::from({
        let order_events = order_events.clone();
        move |event: &OrderEventAny| order_events.borrow_mut().push(event.clone())
    });
    let position_topic = switchboard::get_event_position_topic(position.strategy_id);
    let order_topic = switchboard::get_event_order_topic(order.strategy_id());
    msgbus::subscribe_position_events(position_topic.into(), position_handler.clone(), None);
    msgbus::subscribe_order_events(order_topic.into(), order_handler.clone(), None);

    let fill = TestOrderEventStubs::filled(
        &order,
        &execution_engine
            .cache()
            .borrow()
            .instrument(&instrument_id)
            .unwrap()
            .clone(),
        Some(TradeId::new("T-MATCHING")),
        Some(position.id),
        None,
        None,
        None,
        None,
        None,
        Some(account_id),
    );
    execution_engine.process(&fill);
    msgbus::unsubscribe_position_events(position_topic.into(), &position_handler);
    msgbus::unsubscribe_order_events(order_topic.into(), &order_handler);

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&order.client_order_id()).unwrap();
    let cached_position = cache.position(&position.id).unwrap();
    assert_eq!(cached_order.status(), OrderStatus::Filled);
    assert_eq!(cached_order.filled_qty(), Quantity::from(1));
    assert_eq!(cached_position.quantity, Quantity::from(2));
    assert_eq!(order_events.borrow().len(), 1);
    assert!(matches!(order_events.borrow()[0], OrderEventAny::Filled(_)));
    assert_eq!(position_events.borrow().len(), 1);
    assert!(matches!(
        position_events.borrow()[0],
        PositionEvent::PositionChanged(_)
    ));
}

/// A fill whose `account_id` or `strategy_id` differs from the target position must still be
/// applied. Netting position IDs are `{instrument_id}-{strategy_id}`, so two accounts trading
/// one instrument under one strategy share a position ID; and external order claims can be
/// handed to a successor strategy while the predecessor's positions stay cached. Rejecting on
/// either field would drop venue-confirmed fills.
#[rstest]
#[case::foreign_account(AccountId::from("FOREIGN-ACCOUNT"), StrategyId::test_default())]
#[case::foreign_strategy(AccountId::test_default(), StrategyId::from("FOREIGN-STRATEGY"))]
fn test_fill_with_foreign_account_or_strategy_is_still_applied(
    mut execution_engine: ExecutionEngine,
    #[case] account_id: AccountId,
    #[case] strategy_id: StrategyId,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let instrument_id = InstrumentId::from("AUD/USD.SIM");
    let (position, order) = prepare_order_targeting_cached_position(
        &mut execution_engine,
        instrument_id,
        account_id,
        strategy_id,
        OrderSide::Buy,
        Quantity::from(1),
    );

    let fill = TestOrderEventStubs::filled(
        &order,
        &execution_engine
            .cache()
            .borrow()
            .instrument(&instrument_id)
            .unwrap()
            .clone(),
        Some(TradeId::new("T-FOREIGN-OK")),
        Some(position.id),
        None,
        None,
        None,
        None,
        None,
        Some(account_id),
    );
    execution_engine.process(&fill);

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&order.client_order_id()).unwrap();
    let cached_position = cache.position(&position.id).unwrap();
    assert_eq!(cached_order.status(), OrderStatus::Filled);
    assert_eq!(cached_order.filled_qty(), Quantity::from(1));
    assert_eq!(cached_position.quantity, Quantity::from(2));
}

#[rstest]
fn test_oversized_foreign_fill_does_not_flip_position(mut execution_engine: ExecutionEngine) {
    let instrument_id = gbpusd_sim().id;
    let (position, order) = prepare_order_targeting_cached_position(
        &mut execution_engine,
        instrument_id,
        AccountId::test_default(),
        StrategyId::test_default(),
        OrderSide::Sell,
        Quantity::from(2),
    );
    let fill = TestOrderEventStubs::filled(
        &order,
        &execution_engine
            .cache()
            .borrow()
            .instrument(&instrument_id)
            .unwrap()
            .clone(),
        Some(TradeId::new("T-FOREIGN-FLIP")),
        Some(position.id),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    execution_engine.process(&fill);

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&order.client_order_id()).unwrap();
    let cached_position = cache.position(&position.id).unwrap();
    assert_eq!(cached_order.status(), OrderStatus::Accepted);
    assert_eq!(cached_position.side, position.side);
    assert_eq!(cached_position.quantity, position.quantity);
    assert_eq!(cached_position.trade_ids, position.trade_ids);
    assert!(
        cache
            .position_snapshots(Some(&position.id), None)
            .is_empty()
    );
    assert_eq!(cache.positions(None, None, None, None, None).len(), 1);
}

#[rstest]
fn test_process_filled_order_publishes_fill_order_position_topics_in_order(
    mut execution_engine: ExecutionEngine,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let fills_topic = switchboard::get_order_filled_topic(instrument.id());
    let order_topic = switchboard::get_event_order_topic(order.strategy_id());
    let position_topic = switchboard::get_event_position_topic(order.strategy_id());
    let received = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));
    let received_positions = Rc::new(RefCell::new(Vec::<PositionEvent>::new()));
    let topics = Rc::new(RefCell::new(Vec::<&'static str>::new()));
    let fills_handler = TypedHandler::from({
        let received = received.clone();
        let topics = topics.clone();
        move |event: &OrderEventAny| {
            topics.borrow_mut().push("fills");
            received.borrow_mut().push(event.clone());
        }
    });
    let order_handler = TypedHandler::from({
        let topics = topics.clone();
        move |_event: &OrderEventAny| {
            topics.borrow_mut().push("orders");
        }
    });
    let position_handler = TypedHandler::from({
        let received_positions = received_positions.clone();
        let topics = topics.clone();
        move |event: &PositionEvent| {
            topics.borrow_mut().push("positions");
            received_positions.borrow_mut().push(event.clone());
        }
    });
    msgbus::subscribe_order_events(fills_topic.into(), fills_handler.clone(), None);
    msgbus::subscribe_order_events(order_topic.into(), order_handler.clone(), None);
    msgbus::subscribe_position_events(position_topic.into(), position_handler.clone(), None);

    let event = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("T-001"),
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        Some(Money::from("2 USD")),
    ));

    execution_engine.process(&event);
    msgbus::unsubscribe_order_events(fills_topic.into(), &fills_handler);
    msgbus::unsubscribe_order_events(order_topic.into(), &order_handler);
    msgbus::unsubscribe_position_events(position_topic.into(), &position_handler);

    let received = received.borrow();
    let received_positions = received_positions.borrow();
    assert_eq!(received.len(), 1);
    assert!(matches!(received[0], OrderEventAny::Filled(_)));
    assert_eq!(received[0].client_order_id(), order.client_order_id());
    assert_eq!(received[0].instrument_id(), instrument.id());
    assert_eq!(received_positions.len(), 1);
    let PositionEvent::PositionOpened(opened) = &received_positions[0] else {
        panic!("position event should be PositionOpened");
    };
    assert_eq!(opened.realized_pnl, Some(Money::from("-2 USD")));
    assert_eq!(topics.borrow().as_slice(), ["fills", "orders", "positions"]);
}

#[rstest]
fn test_fill_void_updates_order_and_position_before_publication(
    mut execution_engine: ExecutionEngine,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let trade_id = TradeId::new("T-VOID-001");
    let filled = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        trade_id,
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::from("1.00000"),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        Some(Money::from("2 USD")),
    ));
    execution_engine.process(&filled);

    let position_id = *execution_engine
        .cache()
        .borrow()
        .position_ids(None, None, None, None)
        .iter()
        .next()
        .expect("fill should open a position");
    let observed = Rc::new(RefCell::new(Vec::new()));
    let observed_positions = Rc::new(RefCell::new(Vec::new()));
    let cache = execution_engine.cache().clone();
    let handler = TypedHandler::from({
        let observed = observed.clone();
        move |event: &OrderEventAny| {
            if matches!(event, OrderEventAny::FillVoided(_)) {
                let cache = cache.borrow();
                let order = cache
                    .order(&event.client_order_id())
                    .expect("corrected order should be cached before publication");
                let position = cache
                    .position(&position_id)
                    .expect("corrected position should be cached before publication");
                observed.borrow_mut().push((
                    order.status(),
                    order.filled_qty(),
                    position.quantity,
                    position.fill_voids.len(),
                ));
            }
        }
    });
    let topic = switchboard::get_event_order_topic(order.strategy_id());
    let position_topic = switchboard::get_event_position_topic(order.strategy_id());
    let position_handler = TypedHandler::from({
        let observed_positions = observed_positions.clone();
        move |event: &PositionEvent| {
            observed_positions.borrow_mut().push(event.clone());
        }
    });
    msgbus::subscribe_order_events(topic.into(), handler.clone(), None);
    msgbus::subscribe_position_events(position_topic.into(), position_handler.clone(), None);

    let voided = OrderEventAny::FillVoided(
        OrderFillVoidedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(instrument.id())
            .client_order_id(order.client_order_id())
            .venue_order_id(VenueOrderId::from("V-001"))
            .account_id(AccountId::test_default())
            .trade_id(trade_id)
            .voided_qty(Quantity::from(50_000))
            .commission_voided(Money::from("1 USD"))
            .order_side(order.order_side())
            .order_type(order.order_type())
            .last_px(Price::from("1.00000"))
            .currency(instrument.quote_currency())
            .liquidity_side(LiquiditySide::Maker)
            .build(),
    );
    execution_engine.process(&voided);
    msgbus::unsubscribe_order_events(topic.into(), &handler);
    msgbus::unsubscribe_position_events(position_topic.into(), &position_handler);

    let cache = execution_engine.cache().borrow();
    let corrected_order = cache.order(&order.client_order_id()).unwrap();
    let corrected_position = cache.position(&position_id).unwrap();

    assert_eq!(corrected_order.status(), OrderStatus::Voided);
    assert_eq!(corrected_order.filled_qty(), Quantity::from(50_000));
    assert_eq!(corrected_order.voided_qty(), Quantity::from(50_000));
    assert_eq!(
        corrected_order.commissions().get(&Currency::USD()).copied(),
        Some(Money::from("1 USD"))
    );
    assert_eq!(corrected_position.quantity, Quantity::from(50_000));
    assert_eq!(corrected_position.fill_voids.len(), 1);
    assert_eq!(corrected_position.commissions(), vec![Money::from("1 USD")]);
    let observed_positions = observed_positions.borrow();
    assert_eq!(observed_positions.len(), 1);
    let PositionEvent::PositionChanged(position_changed) = &observed_positions[0] else {
        panic!("expected corrected position change event");
    };
    assert_eq!(position_changed.position_id, position_id);
    assert_eq!(position_changed.quantity, Quantity::from(50_000));
    assert_eq!(position_changed.last_qty, Quantity::from(50_000));
    assert_eq!(
        observed.borrow().as_slice(),
        &[(
            OrderStatus::Voided,
            Quantity::from(50_000),
            Quantity::from(50_000),
            1,
        )]
    );
}

#[rstest]
fn test_fill_void_position_change_reports_unrealized_pnl_at_voided_price(
    mut execution_engine: ExecutionEngine,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let opening = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-OPEN-002")),
        None,
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    execution_engine.process(&opening);

    let position_id = *execution_engine
        .cache()
        .borrow()
        .position_ids(None, None, None, None)
        .iter()
        .next()
        .expect("fill should open a position");
    let reducing_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(50_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            reducing_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(
        &reducing_order,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &reducing_order,
        AccountId::test_default(),
        VenueOrderId::from("V-002"),
    ));

    let reducing_order = cached_order_or(&execution_engine, &reducing_order);
    let reducing = TestOrderEventStubs::filled(
        &reducing_order,
        &instrument,
        Some(TradeId::new("T-VOID-002")),
        Some(position_id),
        Some(Price::from("1.00100")),
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    execution_engine.process(&reducing);

    let observed_positions = Rc::new(RefCell::new(Vec::new()));
    let position_topic = switchboard::get_event_position_topic(order.strategy_id());

    let position_handler = TypedHandler::from({
        let observed_positions = observed_positions.clone();
        move |event: &PositionEvent| {
            observed_positions.borrow_mut().push(event.clone());
        }
    });

    msgbus::subscribe_position_events(position_topic.into(), position_handler.clone(), None);

    let voided = build_fill_void_from_cached_fill(
        &execution_engine,
        "O-19700101-000000-001-001-2",
        "T-VOID-002",
        Quantity::from(20_000),
    );
    execution_engine.process(&voided);
    msgbus::unsubscribe_position_events(position_topic.into(), &position_handler);

    let observed_positions = observed_positions.borrow();
    assert_eq!(observed_positions.len(), 1);

    let PositionEvent::PositionChanged(position_changed) = &observed_positions[0] else {
        panic!("expected corrected position change event");
    };

    // The reduced position held 50_000 worth 50.00 USD at the voided price
    assert_eq!(position_changed.quantity, Quantity::from(70_000));
    assert_eq!(position_changed.unrealized_pnl, Money::from("70.00 USD"));
}

#[rstest]
fn test_fill_void_position_validation_failure_leaves_order_unchanged(
    mut execution_engine: ExecutionEngine,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let trade_id = TradeId::new("T-VOID-MISSING-FRAGMENT");
    let filled = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        trade_id,
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::from("1.00000"),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        Some(Money::from("2 USD")),
    ));
    execution_engine.process(&filled);

    let position_id = *execution_engine
        .cache()
        .borrow()
        .position_ids(None, None, None, None)
        .iter()
        .next()
        .expect("fill should open a position");
    {
        let mut cache = execution_engine.cache().borrow_mut();
        let mut position = cache.position_mut(&position_id).unwrap();
        position.replay_events.clear();
    }

    let voided = OrderEventAny::FillVoided(
        OrderFillVoidedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(instrument.id())
            .client_order_id(order.client_order_id())
            .venue_order_id(VenueOrderId::from("V-001"))
            .account_id(AccountId::test_default())
            .trade_id(trade_id)
            .voided_qty(order.quantity())
            .commission_voided(Money::from("2 USD"))
            .order_side(order.order_side())
            .order_type(order.order_type())
            .last_px(Price::from("1.00000"))
            .currency(instrument.quote_currency())
            .liquidity_side(LiquiditySide::Maker)
            .build(),
    );
    execution_engine.process(&voided);

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&order.client_order_id()).unwrap();
    let position = cache.position(&position_id).unwrap();

    assert_eq!(cached_order.status(), OrderStatus::Filled);
    assert_eq!(cached_order.filled_qty(), order.quantity());
    assert_eq!(
        cached_order.voided_qty(),
        Quantity::zero(order.quantity().precision),
    );
    assert_eq!(position.quantity, order.quantity());
    assert!(position.fill_voids.is_empty());
}

#[rstest]
fn test_terminal_fill_void_rejects_late_fill_without_opening_position(
    mut execution_engine: ExecutionEngine,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::test_default();
    let trade_id = TradeId::new("T-VOID-TERMINAL");
    let voided = OrderEventAny::FillVoided(
        OrderFillVoidedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(instrument.id())
            .client_order_id(order.client_order_id())
            .venue_order_id(venue_order_id)
            .account_id(account_id)
            .trade_id(trade_id)
            .voided_qty(order.quantity())
            .order_side(order.order_side())
            .order_type(order.order_type())
            .last_px(Price::from("1.00000"))
            .currency(instrument.quote_currency())
            .liquidity_side(LiquiditySide::NoLiquiditySide)
            .build(),
    );
    let late_fill = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        venue_order_id,
        account_id,
        trade_id,
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::from("1.00000"),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        None,
    ));

    execution_engine.process(&voided);
    execution_engine.process(&late_fill);

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(cached_order.status(), OrderStatus::Voided);
    assert_eq!(cached_order.filled_qty(), Quantity::from(0));
    assert_eq!(cached_order.voided_qty(), order.quantity());
    assert!(cache.positions(None, None, None, None, None).is_empty());
    assert!(
        cached_order
            .events()
            .iter()
            .all(|event| !matches!(event, OrderEventAny::Filled(_)))
    );
}

#[rstest]
fn test_process_fill_resolved_by_venue_order_id_rewrites_client_order_id_and_preserves_topic_order(
    mut execution_engine: ExecutionEngine,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let fills_topic = switchboard::get_order_filled_topic(instrument.id());
    let order_topic = switchboard::get_event_order_topic(order.strategy_id());
    let position_topic = switchboard::get_event_position_topic(order.strategy_id());
    let received_fills = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));
    let received_orders = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));
    let received_positions = Rc::new(RefCell::new(Vec::<PositionEvent>::new()));
    let topics = Rc::new(RefCell::new(Vec::<&'static str>::new()));
    let fills_handler = TypedHandler::from({
        let received_fills = received_fills.clone();
        let topics = topics.clone();
        move |event: &OrderEventAny| {
            topics.borrow_mut().push("fills");
            received_fills.borrow_mut().push(event.clone());
        }
    });
    let order_handler = TypedHandler::from({
        let received_orders = received_orders.clone();
        let topics = topics.clone();
        move |event: &OrderEventAny| {
            topics.borrow_mut().push("orders");
            received_orders.borrow_mut().push(event.clone());
        }
    });
    let position_handler = TypedHandler::from({
        let received_positions = received_positions.clone();
        let topics = topics.clone();
        move |event: &PositionEvent| {
            topics.borrow_mut().push("positions");
            received_positions.borrow_mut().push(event.clone());
        }
    });
    msgbus::subscribe_order_events(fills_topic.into(), fills_handler.clone(), None);
    msgbus::subscribe_order_events(order_topic.into(), order_handler.clone(), None);
    msgbus::subscribe_position_events(position_topic.into(), position_handler.clone(), None);

    let event = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        ClientOrderId::from("WEB-ONLY-001"),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("T-001"),
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        Some(Money::from("2 USD")),
    ));

    execution_engine.process(&event);
    msgbus::unsubscribe_order_events(fills_topic.into(), &fills_handler);
    msgbus::unsubscribe_order_events(order_topic.into(), &order_handler);
    msgbus::unsubscribe_position_events(position_topic.into(), &position_handler);

    let cache = execution_engine.cache().borrow();
    let order_after = cache
        .order(&order.client_order_id())
        .expect("cached order should still be addressable by original client order id");
    let received_fills = received_fills.borrow();
    let received_orders = received_orders.borrow();
    let received_positions = received_positions.borrow();

    assert_eq!(order_after.status(), OrderStatus::Filled);
    assert_eq!(received_fills.len(), 1);
    assert_eq!(received_orders.len(), 1);
    assert_eq!(received_positions.len(), 1);
    assert_eq!(received_fills[0].client_order_id(), order.client_order_id());
    assert_eq!(
        received_orders[0].client_order_id(),
        order.client_order_id()
    );
    assert_eq!(topics.borrow().as_slice(), ["fills", "orders", "positions"]);
}

#[rstest]
fn test_process_non_fill_event_resolved_by_venue_order_id_rewrites_client_order_id(
    mut execution_engine: ExecutionEngine,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let order_topic = switchboard::get_event_order_topic(order.strategy_id());
    let cancels_topic = switchboard::get_order_canceled_topic(order.instrument_id());
    let received_orders = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));
    let received_cancels = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));
    let order_handler = TypedHandler::from({
        let received_orders = received_orders.clone();
        move |event: &OrderEventAny| {
            received_orders.borrow_mut().push(event.clone());
        }
    });
    let cancels_handler = TypedHandler::from({
        let received_cancels = received_cancels.clone();
        move |event: &OrderEventAny| {
            received_cancels.borrow_mut().push(event.clone());
        }
    });
    msgbus::subscribe_order_events(order_topic.into(), order_handler.clone(), None);
    msgbus::subscribe_order_events(cancels_topic.into(), cancels_handler.clone(), None);

    let event = OrderEventAny::Canceled(build_order_canceled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        ClientOrderId::from("WEB-ONLY-CANCEL"),
        Some(VenueOrderId::from("V-001")),
        Some(AccountId::test_default()),
    ));

    execution_engine.process(&event);
    msgbus::unsubscribe_order_events(order_topic.into(), &order_handler);
    msgbus::unsubscribe_order_events(cancels_topic.into(), &cancels_handler);

    let cache = execution_engine.cache().borrow();
    let order_after = cache
        .order(&order.client_order_id())
        .expect("cached order should still be addressable by original client order id");
    let received_orders = received_orders.borrow();
    let received_cancels = received_cancels.borrow();

    assert_eq!(order_after.status(), OrderStatus::Canceled);
    assert_eq!(received_orders.len(), 1);
    assert_eq!(received_cancels.len(), 1);
    assert_eq!(
        received_orders[0].client_order_id(),
        order.client_order_id()
    );
    assert_eq!(
        received_cancels[0].client_order_id(),
        order.client_order_id()
    );
}

#[rstest]
fn test_process_stale_cancel_after_fill_does_not_publish_order_event(
    mut execution_engine: ExecutionEngine,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let fill = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("T-001"),
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        Some(Money::from("2 USD")),
    ));
    execution_engine.process(&fill);

    let order_topic = switchboard::get_event_order_topic(order.strategy_id());
    let cancels_topic = switchboard::get_order_canceled_topic(order.instrument_id());
    let received_orders = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));
    let received_cancels = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));
    let received_portfolio = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));
    let order_handler = TypedHandler::from({
        let received_orders = received_orders.clone();
        move |event: &OrderEventAny| {
            received_orders.borrow_mut().push(event.clone());
        }
    });
    let cancels_handler = TypedHandler::from({
        let received_cancels = received_cancels.clone();
        move |event: &OrderEventAny| {
            received_cancels.borrow_mut().push(event.clone());
        }
    });
    let portfolio_handler = TypedIntoHandler::from({
        let received_portfolio = received_portfolio.clone();
        move |event: OrderEventAny| {
            received_portfolio.borrow_mut().push(event);
        }
    });
    msgbus::subscribe_order_events(order_topic.into(), order_handler.clone(), None);
    msgbus::subscribe_order_events(cancels_topic.into(), cancels_handler.clone(), None);
    msgbus::register_order_event_endpoint(
        MessagingSwitchboard::portfolio_update_order(),
        portfolio_handler,
    );

    let stale_cancel = OrderEventAny::Canceled(build_order_canceled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        Some(VenueOrderId::from("V-001")),
        Some(AccountId::test_default()),
    ));

    execution_engine.process(&stale_cancel);
    msgbus::unsubscribe_order_events(order_topic.into(), &order_handler);
    msgbus::unsubscribe_order_events(cancels_topic.into(), &cancels_handler);

    let cache = execution_engine.cache().borrow();
    let order_after = cache
        .order(&order.client_order_id())
        .expect("cached order should remain available after stale cancel");
    let received_orders = received_orders.borrow();
    let received_cancels = received_cancels.borrow();
    let received_portfolio = received_portfolio.borrow();

    assert_eq!(order_after.status(), OrderStatus::Filled);
    assert!(received_orders.is_empty());
    assert!(received_cancels.is_empty());
    assert!(received_portfolio.is_empty());
}

#[rstest]
fn test_process_same_side_fill_publishes_position_changed_after_order_topic(
    mut execution_engine: ExecutionEngine,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let opening_fill = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("T-001"),
        order.order_side(),
        order.order_type(),
        Quantity::from(50_000),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        Some(Money::from("1 USD")),
    ));
    execution_engine.process(&opening_fill);

    let fills_topic = switchboard::get_order_filled_topic(instrument.id());
    let order_topic = switchboard::get_event_order_topic(order.strategy_id());
    let position_topic = switchboard::get_event_position_topic(order.strategy_id());
    let received_positions = Rc::new(RefCell::new(Vec::<PositionEvent>::new()));
    let topics = Rc::new(RefCell::new(Vec::<&'static str>::new()));
    let fills_handler = TypedHandler::from({
        let topics = topics.clone();
        move |_event: &OrderEventAny| {
            topics.borrow_mut().push("fills");
        }
    });
    let order_handler = TypedHandler::from({
        let topics = topics.clone();
        move |_event: &OrderEventAny| {
            topics.borrow_mut().push("orders");
        }
    });
    let position_handler = TypedHandler::from({
        let received_positions = received_positions.clone();
        let topics = topics.clone();
        move |event: &PositionEvent| {
            topics.borrow_mut().push("positions");
            received_positions.borrow_mut().push(event.clone());
        }
    });
    msgbus::subscribe_order_events(fills_topic.into(), fills_handler.clone(), None);
    msgbus::subscribe_order_events(order_topic.into(), order_handler.clone(), None);
    msgbus::subscribe_position_events(position_topic.into(), position_handler.clone(), None);

    let event = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("T-002"),
        order.order_side(),
        order.order_type(),
        Quantity::from(25_000),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        Some(Money::from("1 USD")),
    ));

    execution_engine.process(&event);
    msgbus::unsubscribe_order_events(fills_topic.into(), &fills_handler);
    msgbus::unsubscribe_order_events(order_topic.into(), &order_handler);
    msgbus::unsubscribe_position_events(position_topic.into(), &position_handler);

    let received_positions = received_positions.borrow();
    assert_eq!(received_positions.len(), 1);
    assert!(matches!(
        received_positions[0],
        PositionEvent::PositionChanged(_)
    ));
    assert_eq!(topics.borrow().as_slice(), ["fills", "orders", "positions"]);
}

#[rstest]
fn test_process_same_side_fill_snapshot_preserves_position_history(
    mut execution_engine_with_config: ExecutionEngine,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (instrument, order) = prepare_accepted_order(&mut execution_engine_with_config);
    let opening_fill = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("T-SNAPSHOT-OPEN"),
        order.order_side(),
        order.order_type(),
        Quantity::from(50_000),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        Some(Money::from("1 USD")),
    ));
    execution_engine_with_config.process(&opening_fill);

    let position_id = *execution_engine_with_config
        .cache()
        .borrow()
        .position_id(&order.client_order_id())
        .unwrap();
    let topic = switchboard::get_snapshot_position_topic(position_id);
    let pattern: msgbus::MStr<msgbus::Pattern> = topic.as_ref().into();
    let (handler, saver) = get_any_saving_handler::<PositionStateSnapshot>(None);
    msgbus::subscribe_any(pattern, handler.clone(), None);

    let fill = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("T-SNAPSHOT-UPDATE"),
        order.order_side(),
        order.order_type(),
        Quantity::from(25_000),
        Price::from_str("1.0001").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        Some(position_id),
        Some(Money::from("2 USD")),
    ));
    execution_engine_with_config.process(&fill);
    msgbus::unsubscribe_any(pattern, &handler);

    let snapshots = saver.get_messages();
    let cached = execution_engine_with_config.cache().borrow();
    let position = cached.position(&position_id).unwrap();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(
        serde_json::to_value(&snapshots[0].position).unwrap(),
        serde_json::to_value(&*position).unwrap(),
    );
    assert_eq!(snapshots[0].position.events.len(), 2);
    assert_eq!(snapshots[0].position.replay_events.len(), 2);
    assert_eq!(snapshots[0].position.trade_ids.len(), 2);
}

#[rstest]
fn test_process_closing_fill_updates_cache_before_publishing_position_closed(
    mut execution_engine: ExecutionEngine,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (instrument, opening_order) = prepare_accepted_order(&mut execution_engine);
    let opening_fill = OrderEventAny::Filled(build_order_filled(
        opening_order.trader_id(),
        opening_order.strategy_id(),
        instrument.id(),
        opening_order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("T-OPEN"),
        opening_order.order_side(),
        opening_order.order_type(),
        opening_order.quantity(),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        Some(Money::from("1 USD")),
    ));
    execution_engine.process(&opening_fill);

    let closing_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(opening_order.trader_id())
        .strategy_id(opening_order.strategy_id())
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
        .side(OrderSide::Sell)
        .quantity(opening_order.quantity())
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            closing_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();

    let closing_submitted =
        TestOrderEventStubs::submitted(&closing_order, AccountId::test_default());
    execution_engine.process(&closing_submitted);
    let closing_accepted = TestOrderEventStubs::accepted(
        &closing_order,
        AccountId::test_default(),
        VenueOrderId::from("V-002"),
    );
    execution_engine.process(&closing_accepted);

    let position_topic = switchboard::get_event_position_topic(closing_order.strategy_id());
    let instrument_id = instrument.id();
    let venue = instrument_id.venue;
    let account_id = AccountId::test_default();
    let observed_cache_open = Rc::new(RefCell::new(Vec::<bool>::new()));
    let position_handler = TypedHandler::from({
        let cache = Rc::clone(execution_engine.cache());
        let observed_cache_open = observed_cache_open.clone();
        move |event: &PositionEvent| {
            if matches!(event, PositionEvent::PositionClosed(_)) {
                observed_cache_open
                    .borrow_mut()
                    .push(cache.borrow().has_positions_open(
                        Some(&venue),
                        Some(&instrument_id),
                        None,
                        Some(&account_id),
                        None,
                    ));
            }
        }
    });
    msgbus::subscribe_position_events(position_topic.into(), position_handler.clone(), None);

    let closing_fill = OrderEventAny::Filled(build_order_filled(
        closing_order.trader_id(),
        closing_order.strategy_id(),
        instrument_id,
        closing_order.client_order_id(),
        VenueOrderId::from("V-002"),
        account_id,
        TradeId::new("T-CLOSE"),
        closing_order.order_side(),
        closing_order.order_type(),
        closing_order.quantity(),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        Some(Money::from("1 USD")),
    ));

    execution_engine.process(&closing_fill);
    msgbus::unsubscribe_position_events(position_topic.into(), &position_handler);

    assert_eq!(observed_cache_open.borrow().as_slice(), &[false]);
}

#[rstest]
fn test_process_leg_fill_without_order_updates_position_and_publishes_order_before_position(
    mut execution_engine: ExecutionEngine,
    #[values(false, true)] load_from_database: bool,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (instrument, fill, expected_position_id) =
        prepare_leg_fill_without_order(&execution_engine);
    let (database, database_control) = FailNthAddOrderDatabase::create();
    database_control.set_instruments([instrument.clone()]);
    execution_engine
        .cache()
        .borrow_mut()
        .set_database(Box::new(database));

    if load_from_database {
        execution_engine
            .cache()
            .borrow_mut()
            .purge_instrument(instrument.id());
    }

    let strategy_id = fill.strategy_id;
    let client_order_id = fill.client_order_id;

    let fills_topic = switchboard::get_order_filled_topic(instrument.id());
    let order_topic = switchboard::get_event_order_topic(strategy_id);
    let position_topic = switchboard::get_event_position_topic(strategy_id);
    let received_fills = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));
    let received_orders = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));
    let received_positions = Rc::new(RefCell::new(Vec::<PositionEvent>::new()));
    let received_portfolio = Rc::new(RefCell::new(Vec::<(OrderEventAny, usize)>::new()));
    let topics = Rc::new(RefCell::new(Vec::<&'static str>::new()));

    let fills_handler = TypedHandler::from({
        let received_fills = received_fills.clone();
        let topics = topics.clone();
        move |event: &OrderEventAny| {
            topics.borrow_mut().push("fills");
            received_fills.borrow_mut().push(event.clone());
        }
    });
    let order_handler = TypedHandler::from({
        let received_orders = received_orders.clone();
        let topics = topics.clone();
        move |event: &OrderEventAny| {
            topics.borrow_mut().push("orders");
            received_orders.borrow_mut().push(event.clone());
        }
    });
    let position_handler = TypedHandler::from({
        let received_positions = received_positions.clone();
        let topics = topics.clone();
        move |event: &PositionEvent| {
            topics.borrow_mut().push("positions");
            received_positions.borrow_mut().push(event.clone());
        }
    });
    let portfolio_handler = TypedIntoHandler::from({
        let cache = Rc::clone(execution_engine.cache());
        let received_portfolio = received_portfolio.clone();
        let topics = topics.clone();
        move |event: OrderEventAny| {
            topics.borrow_mut().push("portfolio");
            let positions = cache
                .borrow()
                .positions_total_count(None, None, None, None, None);
            received_portfolio.borrow_mut().push((event, positions));
        }
    });

    msgbus::subscribe_order_events(fills_topic.into(), fills_handler.clone(), None);
    msgbus::subscribe_order_events(order_topic.into(), order_handler.clone(), None);
    msgbus::subscribe_position_events(position_topic.into(), position_handler.clone(), None);
    msgbus::register_order_event_endpoint(
        MessagingSwitchboard::portfolio_update_order(),
        portfolio_handler,
    );

    let event = OrderEventAny::Filled(fill);

    execution_engine.process(&event);
    msgbus::unsubscribe_order_events(fills_topic.into(), &fills_handler);
    msgbus::unsubscribe_order_events(order_topic.into(), &order_handler);
    msgbus::unsubscribe_position_events(position_topic.into(), &position_handler);

    let received_portfolio = received_portfolio.borrow();
    let received_orders = received_orders.borrow();
    let received_positions = received_positions.borrow();
    let cache = execution_engine.cache().borrow();
    let position = cache
        .position(&expected_position_id)
        .expect("leg fill should open a position");

    assert!(received_fills.borrow().is_empty());
    assert_eq!(received_portfolio.len(), 1);
    let OrderEventAny::Filled(portfolio_fill) = &received_portfolio[0].0 else {
        panic!("portfolio endpoint should receive the leg fill");
    };
    assert_eq!(portfolio_fill.position_id, Some(expected_position_id));
    assert_eq!(received_portfolio[0].1, 0);
    assert_eq!(received_orders.len(), 1);
    assert_eq!(received_orders[0].client_order_id(), client_order_id);
    let OrderEventAny::Filled(order_fill) = &received_orders[0] else {
        panic!("order topic should receive the leg fill");
    };
    assert_eq!(order_fill.position_id, Some(expected_position_id));
    assert_eq!(received_positions.len(), 1);
    assert!(matches!(
        received_positions[0],
        PositionEvent::PositionOpened(_)
    ));
    assert_eq!(position.id, expected_position_id);
    assert_eq!(position.opening_order_id, client_order_id);
    assert_eq!(position.quantity, Quantity::from(1));
    assert!(!cache.order_exists(&client_order_id));
    assert_eq!(cache.position_id(&client_order_id), None);
    assert_eq!(
        topics.borrow().as_slice(),
        ["portfolio", "orders", "positions"]
    );
    drop(position);
    drop(cache);
    let mut cache = execution_engine.cache().borrow_mut();
    assert!(cache.check_integrity());

    cache.clear_index();
    cache.build_index();
    let instrument_id = instrument.id();
    assert!(cache.position(&expected_position_id).is_some());
    assert!(!cache.order_exists(&client_order_id));
    assert_eq!(cache.position_id(&client_order_id), None);
    assert_eq!(
        cache.positions_open_count(
            Some(&instrument_id.venue),
            Some(&instrument_id),
            Some(&strategy_id),
            None,
            None,
        ),
        1,
    );
    assert!(cache.check_integrity());
    assert_eq!(
        database_control.instrument_loads(),
        if load_from_database {
            vec![instrument.id()]
        } else {
            vec![]
        }
    );
}

#[rstest]
fn test_process_duplicate_leg_fill_without_order_does_not_reapply_position(
    mut execution_engine: ExecutionEngine,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (_instrument, fill, expected_position_id) =
        prepare_leg_fill_without_order(&execution_engine);
    let event = OrderEventAny::Filled(fill.clone());

    let received_portfolio = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));
    let portfolio_handler = TypedIntoHandler::from({
        let received_portfolio = received_portfolio.clone();
        move |event: OrderEventAny| {
            received_portfolio.borrow_mut().push(event);
        }
    });
    msgbus::register_order_event_endpoint(
        MessagingSwitchboard::portfolio_update_order(),
        portfolio_handler,
    );

    execution_engine.process(&event);
    execution_engine.process(&event);

    let cache = execution_engine.cache().borrow();
    let position = cache
        .position(&expected_position_id)
        .expect("leg fill should open one position");

    assert_eq!(cache.positions_total_count(None, None, None, None, None), 1);
    assert_eq!(position.quantity, Quantity::from(1));
    assert_eq!(position.trade_ids.len(), 1);
    assert!(position.trade_ids.contains(&fill.trade_id));
    assert_eq!(
        received_portfolio.borrow().len(),
        1,
        "duplicate leg fill must not re-apply portfolio economics"
    );
}

#[rstest]
fn test_process_leg_fill_without_order_declines_only_duplicate(
    mut execution_engine: ExecutionEngine,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (_instrument, fill, expected_position_id) =
        prepare_leg_fill_without_order(&execution_engine);
    let declined = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));

    let declined_handler = TypedHandler::from({
        let declined = declined.clone();
        move |event: &OrderEventAny| {
            declined.borrow_mut().push(event.clone());
        }
    });

    msgbus::subscribe_order_events(
        "events.order_fill_declined.*".into(),
        declined_handler,
        None,
    );
    let event = OrderEventAny::Filled(fill);

    execution_engine.process(&event);
    let declined_after_apply = declined.borrow().clone();
    execution_engine.process(&event);

    let cache = execution_engine.cache().borrow();
    let position = cache
        .position(&expected_position_id)
        .expect("leg fill should open one position");

    assert_eq!(declined_after_apply, Vec::<OrderEventAny>::new());
    assert_eq!(*declined.borrow(), vec![event]);
    assert_eq!(position.quantity, Quantity::from(1));
}

#[rstest]
fn test_hedging_leg_fill_without_order_reuses_position_for_same_synthetic_leg(
    mut execution_engine: ExecutionEngine,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (_instrument, fill, _) = prepare_leg_fill_without_order(&execution_engine);
    let strategy_id = fill.strategy_id;
    let client_order_id = fill.client_order_id;
    execution_engine.register_oms_type(strategy_id, OmsType::Hedging);

    execution_engine.process(&OrderEventAny::Filled(fill.clone()));
    let position_id = {
        let cache = execution_engine.cache().borrow();
        let positions = cache.positions_open(
            Some(&fill.instrument_id.venue),
            Some(&fill.instrument_id),
            Some(&strategy_id),
            Some(&fill.account_id),
            None,
        );

        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].opening_order_id, client_order_id);
        assert_eq!(positions[0].quantity, Quantity::from(1));
        assert!(!cache.order_exists(&client_order_id));
        assert_eq!(cache.position_id(&client_order_id), None);
        positions[0].id
    };

    let mut second_fill = fill.clone();
    second_fill.trade_id = TradeId::new("T-LEG-002");
    second_fill.venue_order_id = VenueOrderId::from("V-SPREAD-LEG-2");
    second_fill.position_id = None;
    execution_engine.process(&OrderEventAny::Filled(second_fill.clone()));

    let mut cache = execution_engine.cache().borrow_mut();
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 1);
    {
        let position = cache
            .position(&position_id)
            .expect("second leg fill should update the first HEDGING position");
        assert_eq!(position.quantity, Quantity::from(2));
        assert_eq!(position.event_count(), 2);
        assert!(position.trade_ids.contains(&fill.trade_id));
        assert!(position.trade_ids.contains(&second_fill.trade_id));
        assert_eq!(position.opening_order_id, client_order_id);
    }
    assert!(!cache.order_exists(&client_order_id));
    assert_eq!(cache.position_id(&client_order_id), None);
    assert!(cache.check_integrity());
}

/// An orderless leg fill reaches `handle_position_update` without passing through the
/// order-associated path, so it needs the same instrument guard: in HEDGING the supplied
/// `position_id` is accepted when no same-instrument correlation is found, which would
/// otherwise apply a fill for one instrument to a cached position for another.
#[rstest]
fn test_leg_fill_without_order_with_foreign_instrument_is_rejected(
    mut execution_engine: ExecutionEngine,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (_instrument, fill, _) = prepare_leg_fill_without_order(&execution_engine);
    execution_engine.register_oms_type(fill.strategy_id, OmsType::Hedging);

    let foreign_position = stub_position_long(audusd_sim());
    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.add_instrument(audusd_sim().into()).unwrap();
        cache
            .add_position(&foreign_position, OmsType::Hedging)
            .unwrap();
    }

    let mut foreign_fill = fill;
    foreign_fill.position_id = Some(foreign_position.id);
    execution_engine.process(&OrderEventAny::Filled(foreign_fill));

    let cache = execution_engine.cache().borrow();
    let cached = cache.position(&foreign_position.id).unwrap();
    assert_eq!(cached.instrument_id, foreign_position.instrument_id);
    assert_eq!(cached.quantity, foreign_position.quantity);
    assert_eq!(cached.trade_ids, foreign_position.trade_ids);
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 1);
}

#[rstest]
fn test_hedging_leg_fill_without_order_reuses_open_position_after_flip(
    mut execution_engine: ExecutionEngine,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (_instrument, fill, _) = prepare_leg_fill_without_order(&execution_engine);
    let strategy_id = fill.strategy_id;
    let client_order_id = fill.client_order_id;
    execution_engine.register_oms_type(strategy_id, OmsType::Hedging);

    execution_engine.process(&OrderEventAny::Filled(fill.clone()));

    let mut flip_fill = fill.clone();
    flip_fill.trade_id = TradeId::new("T-LEG-002");
    flip_fill.venue_order_id = VenueOrderId::from("V-SPREAD-LEG-2");
    flip_fill.order_side = OrderSide::Sell;
    flip_fill.last_qty = Quantity::from(2);
    flip_fill.position_id = None;
    execution_engine.process(&OrderEventAny::Filled(flip_fill.clone()));

    let flipped_position_id = {
        let cache = execution_engine.cache().borrow();
        let open_positions = cache.positions_open(
            Some(&fill.instrument_id.venue),
            Some(&fill.instrument_id),
            Some(&strategy_id),
            Some(&fill.account_id),
            None,
        );
        let closed_positions = cache.positions_closed(
            Some(&fill.instrument_id.venue),
            Some(&fill.instrument_id),
            Some(&strategy_id),
            Some(&fill.account_id),
            None,
        );

        assert_eq!(open_positions.len(), 1);
        assert_eq!(closed_positions.len(), 1);
        assert_eq!(open_positions[0].opening_order_id, client_order_id);
        assert_eq!(closed_positions[0].opening_order_id, client_order_id);
        assert_eq!(open_positions[0].side, PositionSide::Short);
        assert_eq!(open_positions[0].quantity, Quantity::from(1));
        open_positions[0].id
    };

    let mut subsequent_fill = fill;
    subsequent_fill.trade_id = TradeId::new("T-LEG-003");
    subsequent_fill.venue_order_id = VenueOrderId::from("V-SPREAD-LEG-3");
    subsequent_fill.order_side = OrderSide::Sell;
    subsequent_fill.position_id = None;
    execution_engine.process(&OrderEventAny::Filled(subsequent_fill.clone()));

    let mut cache = execution_engine.cache().borrow_mut();
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 2);
    assert_eq!(cache.positions_open_count(None, None, None, None, None), 1);
    assert_eq!(
        cache.positions_closed_count(None, None, None, None, None),
        1
    );
    {
        let position = cache
            .position(&flipped_position_id)
            .expect("subsequent leg fill should update the open flipped position");
        assert_eq!(position.side, PositionSide::Short);
        assert_eq!(position.quantity, Quantity::from(2));
        assert_eq!(position.event_count(), 2);
        assert!(position.trade_ids.contains(&flip_fill.trade_id));
        assert!(position.trade_ids.contains(&subsequent_fill.trade_id));
    }
    assert!(cache.check_integrity());
}

#[rstest]
fn test_project_reconciliation_fill_applies_no_portfolio_economics_on_cash_account(
    mut execution_engine: ExecutionEngine,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (instrument, order) = prepare_accepted_order(&mut execution_engine);

    let received_portfolio = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));
    let portfolio_handler = TypedIntoHandler::from({
        let received_portfolio = received_portfolio.clone();
        move |event: OrderEventAny| {
            received_portfolio.borrow_mut().push(event);
        }
    });
    msgbus::register_order_event_endpoint(
        MessagingSwitchboard::portfolio_update_order(),
        portfolio_handler,
    );

    let fill = build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("T-RECON-001"),
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Taker,
        None,
        Some(Money::from("2 USD")),
    );

    execution_engine.project_reconciliation_fill(&fill);

    let cache = execution_engine.cache().borrow();
    let order = cache
        .order(&order.client_order_id())
        .expect("order should remain cached");
    assert_eq!(order.filled_qty(), order.quantity());
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(
        cache.positions_total_count(None, None, None, None, None),
        0,
        "projection must not open a position"
    );
    assert!(
        received_portfolio.borrow().is_empty(),
        "projection must not emit portfolio economics"
    );
}

#[rstest]
#[case::process(false)]
#[case::projection(true)]
fn test_overfill_rejection_logs_reason_once(
    mut execution_engine: ExecutionEngine,
    #[case] project: bool,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let last_qty = Quantity::from(200_000);
    let fill: OrderFilled = OrderFilledTestBuilder::new(&order, &instrument)
        .last_qty(last_qty)
        .build()
        .into();
    capture_reconciliation_logs();

    if project {
        execution_engine.project_reconciliation_fill(&fill);
    } else {
        execution_engine.process(&OrderEventAny::Filled(fill));
    }

    assert_eq!(
        take_reconciliation_logs(),
        vec![(
            Level::Warn,
            format!(
                "Order overfill rejected: {} potential_overfill=100000, current_filled=0, \
                last_qty=200000, quantity=100000. Set `allow_overfills=true` in \
                ExecutionEngineConfig to allow overfills.",
                order.client_order_id(),
            ),
        )],
    );
    assert_eq!(
        execution_engine
            .cache()
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .filled_qty(),
        Quantity::from(0),
    );
}

#[rstest]
#[case::cached("ordinary", "cached")]
#[case::account("ordinary", "account")]
#[case::missing("ordinary", "missing")]
#[case::stale("ordinary", "stale")]
#[case::ambiguous("ordinary", "ambiguous")]
#[case::external("external", "account")]
#[case::external_missing("external", "missing")]
#[case::external_ambiguous("external", "ambiguous")]
#[case::leg("leg", "account")]
#[case::default_route("leg", "default")]
#[case::leg_missing("leg", "missing")]
#[case::leg_ambiguous("leg", "ambiguous")]
fn test_fill_oms_uses_ownership(
    mut execution_engine: ExecutionEngine,
    #[case] path: &str,
    #[case] origin: &str,
    #[values(OmsType::Netting, OmsType::Hedging)] owner_oms: OmsType,
    #[values(
        None,
        Some(OmsType::Unspecified),
        Some(OmsType::Netting),
        Some(OmsType::Hedging)
    )]
    override_oms: Option<OmsType>,
    #[values(OmsType::Netting, OmsType::Hedging)] default_oms: OmsType,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();
    let (instrument, mut fill, _) = prepare_leg_fill_without_order(&execution_engine);
    let owner_id = ClientId::from("OWNER");

    let other_oms = if owner_oms == OmsType::Hedging {
        OmsType::Netting
    } else {
        OmsType::Hedging
    };

    if origin != "missing" {
        let owner = StubExecutionClient::new(
            owner_id,
            fill.account_id,
            Venue::from("BROKER"),
            owner_oms,
            None,
        )
        .with_handles_all_order_venues();
        execution_engine.register_client(Box::new(owner)).unwrap();
    }

    let route_account = if matches!(origin, "cached" | "ambiguous") {
        fill.account_id
    } else {
        AccountId::from("OTHER-ACCOUNT")
    };

    let routed = StubExecutionClient::new(
        ClientId::from("ROUTED"),
        route_account,
        if origin == "default" {
            Venue::from("ROUTER")
        } else {
            instrument.id().venue
        },
        other_oms,
        None,
    );

    execution_engine.register_client(Box::new(routed)).unwrap();

    let default = StubExecutionClient::new(
        ClientId::from("DEFAULT"),
        AccountId::from("DEFAULT-ACCOUNT"),
        Venue::from("DEFAULT"),
        default_oms,
        None,
    );
    execution_engine.register_default_client(Box::new(default));

    if path == "external" {
        fill.strategy_id = StrategyId::external();
    }

    if let Some(oms) = override_oms {
        execution_engine.register_oms_type(fill.strategy_id, oms);
    }

    let supplied_position_id = PositionId::from("VENUE-POSITION-123");
    fill.position_id = Some(supplied_position_id);
    if path == "ordinary" {
        fill.client_order_id = ClientOrderId::from("O-OWNER-1");
        let order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(fill.trader_id)
            .strategy_id(fill.strategy_id)
            .instrument_id(fill.instrument_id)
            .client_order_id(fill.client_order_id)
            .side(fill.order_side)
            .quantity(fill.last_qty)
            .build();

        let client_id = match origin {
            "cached" => Some(owner_id),
            "stale" => Some(ClientId::from("DEREGISTERED")),
            _ => None,
        };

        if origin == "cached" {
            execution_engine.execute(TradingCommand::SubmitOrder(SubmitOrder::from_order(
                &order,
                fill.trader_id,
                client_id,
                None,
                UUID4::new(),
                UnixNanos::default(),
            )));

            assert_eq!(
                execution_engine
                    .cache()
                    .borrow()
                    .client_id(&fill.client_order_id),
                Some(&owner_id)
            );
        } else {
            execution_engine
                .cache()
                .borrow_mut()
                .add_order(order.clone(), None, client_id, true)
                .unwrap();
        }

        execution_engine.process(&TestOrderEventStubs::submitted(&order, fill.account_id));
        execution_engine.process(&TestOrderEventStubs::accepted(
            &order,
            fill.account_id,
            fill.venue_order_id,
        ));
    }

    if path == "external" {
        let status = create_order_status_report(
            Some(fill.client_order_id),
            fill.venue_order_id,
            fill.instrument_id,
            OrderStatus::Accepted,
            fill.last_qty,
            Quantity::from(0),
        )
        .with_price(fill.last_px);
        execution_engine.reconcile_order_status_report(&status);
        let mut report = create_fill_report_with_account(
            fill.account_id,
            fill.instrument_id,
            Some(fill.client_order_id),
            fill.venue_order_id,
            fill.trade_id,
            fill.last_qty,
            fill.last_px,
        );
        report.venue_position_id = fill.position_id;
        execution_engine.reconcile_fill_report(&report);
    } else {
        execution_engine.process(&OrderEventAny::Filled(fill.clone()));
    }

    let effective_oms = match override_oms {
        Some(OmsType::Hedging) => OmsType::Hedging,
        Some(OmsType::Netting) => OmsType::Netting,
        _ if matches!(origin, "missing" | "ambiguous") => OmsType::Netting,
        _ => owner_oms,
    };

    let expected_id = if effective_oms == OmsType::Hedging {
        supplied_position_id
    } else if fill.strategy_id.is_external() {
        Cache::default()
            .external_netting_position_id(fill.instrument_id, fill.account_id)
            .unwrap()
    } else {
        PositionId::new(format!("{}-{}", fill.instrument_id, fill.strategy_id))
    };

    let cache = execution_engine.cache().borrow();
    let positions = cache.positions_open(None, None, None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].id, expected_id);
    assert_eq!(positions[0].quantity, Quantity::from(1));
    assert_eq!(positions[0].account_id, fill.account_id);
    assert_eq!(cache.oms_type(&expected_id), Some(effective_oms));

    if path == "leg" {
        assert!(!cache.order_exists(&fill.client_order_id));
    } else {
        let order = cache.order(&fill.client_order_id).unwrap();
        assert_eq!(order.position_id(), Some(expected_id));
        assert_eq!(order.filled_qty(), Quantity::from(1));
        assert_eq!(order.status(), OrderStatus::Filled);
    }
}

fn prepare_leg_fill_without_order(
    execution_engine: &ExecutionEngine,
) -> (InstrumentAny, OrderFilled, PositionId) {
    let account_id = AccountId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = InstrumentAny::from(futures_contract_xcme());
    let client_order_id = ClientOrderId::from("SPREAD-LEG-1");
    let expected_position_id = PositionId::new(format!("{}-{strategy_id}", instrument.id()));

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();

    let fill = build_order_filled(
        TraderId::test_default(),
        strategy_id,
        instrument.id(),
        client_order_id,
        VenueOrderId::from("V-SPREAD-LEG-1"),
        account_id,
        TradeId::new("T-LEG-001"),
        OrderSide::Buy,
        OrderType::Market,
        Quantity::from(1),
        Price::from_str("100.00").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Taker,
        None,
        Some(Money::from("2 USD")),
    );

    (instrument, fill, expected_position_id)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PortfolioNonFillEventKind {
    Accepted,
    Canceled,
    Expired,
    Rejected,
    Updated,
}

#[rstest]
fn test_process_cash_account_fill_sends_portfolio_update_order_endpoint(
    mut execution_engine: ExecutionEngine,
    #[values(false, true)] load_from_database: bool,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let mut account = CashAccount::default();
    account.base.calculate_account_state = true;
    let (instrument, order) =
        prepare_accepted_order_with_account(&mut execution_engine, account.into());
    let (database, database_control) = FailNthAddOrderDatabase::create();
    database_control.set_instruments([instrument.clone()]);
    execution_engine
        .cache()
        .borrow_mut()
        .set_database(Box::new(database));

    if load_from_database {
        execution_engine
            .cache()
            .borrow_mut()
            .purge_instrument_skip_order_guard(instrument.id());
    }

    let received = Rc::new(RefCell::new(Vec::<(
        OrderEventAny,
        OrderStatus,
        usize,
        Option<InstrumentAny>,
    )>::new()));

    let handler = TypedIntoHandler::from({
        let cache = Rc::clone(execution_engine.cache());
        let received = received.clone();
        move |event: OrderEventAny| {
            let status = cache
                .borrow()
                .order(&event.client_order_id())
                .expect("portfolio update should see cached order")
                .status();
            let positions = cache
                .borrow()
                .positions_total_count(None, None, None, None, None);
            let instrument = cache.borrow().instrument(&event.instrument_id()).cloned();
            received
                .borrow_mut()
                .push((event, status, positions, instrument));
        }
    });
    msgbus::register_order_event_endpoint(MessagingSwitchboard::portfolio_update_order(), handler);

    let event = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("T-CASH-001"),
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        Some(Money::from("2 USD")),
    ));

    execution_engine.process(&event);

    let received = received.borrow();
    assert_eq!(received.len(), 1);
    assert!(matches!(received[0].0, OrderEventAny::Filled(_)));
    assert_eq!(received[0].0.client_order_id(), order.client_order_id());
    assert_eq!(received[0].1, OrderStatus::Filled);
    assert_eq!(received[0].2, 0);
    assert_eq!(
        serde_json::to_value(received[0].3.as_ref().unwrap()).unwrap(),
        serde_json::to_value(&instrument).unwrap()
    );
    assert_eq!(
        database_control.instrument_loads(),
        if load_from_database {
            vec![instrument.id()]
        } else {
            vec![]
        }
    );
}

#[rstest]
#[case::accepted(PortfolioNonFillEventKind::Accepted, OrderStatus::Accepted)]
#[case::canceled(PortfolioNonFillEventKind::Canceled, OrderStatus::Canceled)]
#[case::expired(PortfolioNonFillEventKind::Expired, OrderStatus::Expired)]
#[case::rejected(PortfolioNonFillEventKind::Rejected, OrderStatus::Rejected)]
#[case::updated(PortfolioNonFillEventKind::Updated, OrderStatus::Accepted)]
fn test_process_non_fill_order_event_sends_portfolio_update_order_endpoint(
    mut execution_engine: ExecutionEngine,
    #[case] event_kind: PortfolioNonFillEventKind,
    #[case] expected_status: OrderStatus,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let account_id = AccountId::test_default();
    let (instrument, order) = prepare_submitted_limit_order_with_account(
        &mut execution_engine,
        CashAccount::default().into(),
    );

    if matches!(
        event_kind,
        PortfolioNonFillEventKind::Canceled
            | PortfolioNonFillEventKind::Expired
            | PortfolioNonFillEventKind::Updated
    ) {
        let accepted =
            TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("V-001"));
        execution_engine.process(&accepted);
    }

    if event_kind == PortfolioNonFillEventKind::Updated {
        let pending_update = OrderEventAny::PendingUpdate(build_order_pending_update(
            order.trader_id(),
            order.strategy_id(),
            instrument.id(),
            order.client_order_id(),
            account_id,
            Some(VenueOrderId::from("V-001")),
        ));
        execution_engine.process(&pending_update);
    }

    let received = Rc::new(RefCell::new(Vec::<(OrderEventAny, OrderStatus)>::new()));
    let handler = TypedIntoHandler::from({
        let cache = Rc::clone(execution_engine.cache());
        let received = received.clone();
        move |event: OrderEventAny| {
            let status = cache
                .borrow()
                .order(&event.client_order_id())
                .expect("portfolio update should see cached order")
                .status();
            received.borrow_mut().push((event, status));
        }
    });
    msgbus::register_order_event_endpoint(MessagingSwitchboard::portfolio_update_order(), handler);

    let event = build_portfolio_non_fill_event(event_kind, &instrument, &order, account_id);
    let expected_event_type = event.event_type();

    execution_engine.process(&event);

    let received = received.borrow();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].0.event_type(), expected_event_type);
    assert_eq!(received[0].0.client_order_id(), order.client_order_id());
    assert_eq!(received[0].1, expected_status);
}

#[rstest]
fn test_process_margin_account_fill_sends_single_portfolio_update_before_position(
    mut execution_engine: ExecutionEngine,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let account_id = AccountId::test_default();
    let account_state = AccountState::new(
        account_id,
        AccountType::Margin,
        vec![AccountBalance::new(
            Money::from("1000000 USD"),
            Money::from("0 USD"),
            Money::from("1000000 USD"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::USD()),
    );
    let (instrument, order) =
        prepare_accepted_order_with_account(&mut execution_engine, account_state.into());
    let received = Rc::new(RefCell::new(
        Vec::<(OrderEventAny, OrderStatus, usize)>::new(),
    ));
    let handler = TypedIntoHandler::from({
        let cache = Rc::clone(execution_engine.cache());
        let received = received.clone();
        move |event: OrderEventAny| {
            let status = cache
                .borrow()
                .order(&event.client_order_id())
                .expect("portfolio update should see cached order")
                .status();
            let positions = cache
                .borrow()
                .positions_total_count(None, None, None, None, None);
            received.borrow_mut().push((event, status, positions));
        }
    });
    msgbus::register_order_event_endpoint(MessagingSwitchboard::portfolio_update_order(), handler);

    let event = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        account_id,
        TradeId::new("T-MARGIN-001"),
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        Some(Money::from("2 USD")),
    ));

    execution_engine.process(&event);

    let received = received.borrow();
    assert_eq!(received.len(), 1);
    assert!(matches!(received[0].0, OrderEventAny::Filled(_)));
    assert_eq!(received[0].0.client_order_id(), order.client_order_id());
    assert_eq!(received[0].1, OrderStatus::Filled);
    assert_eq!(received[0].2, 0);
    assert_eq!(
        execution_engine
            .cache()
            .borrow()
            .positions_total_count(None, None, None, None, None),
        1,
    );
}

#[rstest]
fn test_process_canceled_order_publishes_order_cancels_topic(
    mut execution_engine: ExecutionEngine,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let cancels_topic = switchboard::get_order_canceled_topic(instrument.id());
    let order_topic = switchboard::get_event_order_topic(order.strategy_id());
    let received = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));
    let topics = Rc::new(RefCell::new(Vec::<&'static str>::new()));
    let cancels_handler = TypedHandler::from({
        let received = received.clone();
        let topics = topics.clone();
        move |event: &OrderEventAny| {
            topics.borrow_mut().push("cancels");
            received.borrow_mut().push(event.clone());
        }
    });
    let order_handler = TypedHandler::from({
        let topics = topics.clone();
        move |_event: &OrderEventAny| {
            topics.borrow_mut().push("orders");
        }
    });
    msgbus::subscribe_order_events(cancels_topic.into(), cancels_handler.clone(), None);
    msgbus::subscribe_order_events(order_topic.into(), order_handler.clone(), None);

    let event = TestOrderEventStubs::canceled(
        &order,
        AccountId::test_default(),
        Some(VenueOrderId::from("V-001")),
    );

    execution_engine.process(&event);
    msgbus::unsubscribe_order_events(cancels_topic.into(), &cancels_handler);
    msgbus::unsubscribe_order_events(order_topic.into(), &order_handler);

    let received = received.borrow();
    assert_eq!(received.len(), 1);
    assert!(matches!(received[0], OrderEventAny::Canceled(_)));
    assert_eq!(received[0].client_order_id(), order.client_order_id());
    assert_eq!(received[0].instrument_id(), instrument.id());
    assert_eq!(topics.borrow().as_slice(), ["orders", "cancels"]);
}

#[derive(Clone, Copy)]
enum InstrumentOrderEventKind {
    Submitted,
    Rejected,
    PendingUpdate,
    PendingCancel,
    ModifyDenied,
    ModifyRejected,
    CancelDenied,
    CancelRejected,
    FillVoided,
}

#[rstest]
#[case::submitted(InstrumentOrderEventKind::Submitted)]
#[case::rejected(InstrumentOrderEventKind::Rejected)]
#[case::pending_update(InstrumentOrderEventKind::PendingUpdate)]
#[case::pending_cancel(InstrumentOrderEventKind::PendingCancel)]
#[case::modify_denied(InstrumentOrderEventKind::ModifyDenied)]
#[case::modify_rejected(InstrumentOrderEventKind::ModifyRejected)]
#[case::cancel_denied(InstrumentOrderEventKind::CancelDenied)]
#[case::cancel_rejected(InstrumentOrderEventKind::CancelRejected)]
#[case::fill_voided(InstrumentOrderEventKind::FillVoided)]
fn test_process_order_event_publishes_instrument_order_event_topic(
    mut execution_engine: ExecutionEngine,
    #[case] event_kind: InstrumentOrderEventKind,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let account_id = AccountId::test_default();
    let (instrument, order) = match event_kind {
        InstrumentOrderEventKind::Submitted | InstrumentOrderEventKind::Rejected => {
            prepare_initialized_market_order_with_account(
                &execution_engine,
                CashAccount::default().into(),
            )
        }
        InstrumentOrderEventKind::PendingUpdate
        | InstrumentOrderEventKind::PendingCancel
        | InstrumentOrderEventKind::ModifyDenied
        | InstrumentOrderEventKind::ModifyRejected
        | InstrumentOrderEventKind::CancelDenied
        | InstrumentOrderEventKind::CancelRejected
        | InstrumentOrderEventKind::FillVoided => prepare_accepted_order_with_account(
            &mut execution_engine,
            CashAccount::default().into(),
        ),
    };

    let topic = match event_kind {
        InstrumentOrderEventKind::Submitted => {
            switchboard::get_order_submitted_topic(instrument.id())
        }
        InstrumentOrderEventKind::Rejected => {
            switchboard::get_order_rejected_topic(instrument.id())
        }
        InstrumentOrderEventKind::PendingUpdate => {
            switchboard::get_order_pending_update_topic(instrument.id())
        }
        InstrumentOrderEventKind::PendingCancel => {
            switchboard::get_order_pending_cancel_topic(instrument.id())
        }
        InstrumentOrderEventKind::ModifyDenied => {
            switchboard::get_order_modify_denied_topic(instrument.id())
        }
        InstrumentOrderEventKind::ModifyRejected => {
            switchboard::get_order_modify_rejected_topic(instrument.id())
        }
        InstrumentOrderEventKind::CancelDenied => {
            switchboard::get_order_cancel_denied_topic(instrument.id())
        }
        InstrumentOrderEventKind::CancelRejected => {
            switchboard::get_order_cancel_rejected_topic(instrument.id())
        }
        InstrumentOrderEventKind::FillVoided => {
            switchboard::get_order_fill_voided_topic(instrument.id())
        }
    };
    let received = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));
    let handler = TypedHandler::from({
        let received = received.clone();
        move |event: &OrderEventAny| {
            received.borrow_mut().push(event.clone());
        }
    });
    msgbus::subscribe_order_events(topic.into(), handler.clone(), None);

    let event = match event_kind {
        InstrumentOrderEventKind::Submitted => TestOrderEventStubs::submitted(&order, account_id),
        InstrumentOrderEventKind::Rejected => OrderEventAny::Rejected(build_order_rejected(
            order.trader_id(),
            order.strategy_id(),
            instrument.id(),
            order.client_order_id(),
            account_id,
        )),
        InstrumentOrderEventKind::PendingUpdate => {
            OrderEventAny::PendingUpdate(build_order_pending_update(
                order.trader_id(),
                order.strategy_id(),
                instrument.id(),
                order.client_order_id(),
                account_id,
                Some(VenueOrderId::from("V-001")),
            ))
        }
        InstrumentOrderEventKind::PendingCancel => {
            OrderEventAny::PendingCancel(build_order_pending_cancel(
                order.trader_id(),
                order.strategy_id(),
                instrument.id(),
                order.client_order_id(),
                account_id,
                Some(VenueOrderId::from("V-001")),
            ))
        }
        InstrumentOrderEventKind::ModifyDenied => OrderEventAny::ModifyDenied(
            OrderModifyDeniedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(instrument.id())
                .client_order_id(order.client_order_id())
                .venue_order_id(VenueOrderId::from("V-001"))
                .account_id(account_id)
                .reason(Ustr::from("not sent"))
                .build(),
        ),
        InstrumentOrderEventKind::ModifyRejected => {
            let pending_update = OrderEventAny::PendingUpdate(build_order_pending_update(
                order.trader_id(),
                order.strategy_id(),
                instrument.id(),
                order.client_order_id(),
                account_id,
                Some(VenueOrderId::from("V-001")),
            ));
            execution_engine.process(&pending_update);

            OrderEventAny::ModifyRejected(build_order_modify_rejected(
                order.trader_id(),
                order.strategy_id(),
                instrument.id(),
                order.client_order_id(),
                account_id,
                Some(VenueOrderId::from("V-001")),
            ))
        }
        InstrumentOrderEventKind::CancelDenied => OrderEventAny::CancelDenied(
            OrderCancelDeniedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(instrument.id())
                .client_order_id(order.client_order_id())
                .venue_order_id(VenueOrderId::from("V-001"))
                .account_id(account_id)
                .reason(Ustr::from("not sent"))
                .build(),
        ),
        InstrumentOrderEventKind::CancelRejected => {
            let pending_cancel = OrderEventAny::PendingCancel(build_order_pending_cancel(
                order.trader_id(),
                order.strategy_id(),
                instrument.id(),
                order.client_order_id(),
                account_id,
                Some(VenueOrderId::from("V-001")),
            ));
            execution_engine.process(&pending_cancel);

            OrderEventAny::CancelRejected(build_order_cancel_rejected(
                order.trader_id(),
                order.strategy_id(),
                instrument.id(),
                order.client_order_id(),
                account_id,
                Some(VenueOrderId::from("V-001")),
            ))
        }
        InstrumentOrderEventKind::FillVoided => OrderEventAny::FillVoided(
            OrderFillVoidedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(instrument.id())
                .client_order_id(order.client_order_id())
                .venue_order_id(VenueOrderId::from("V-001"))
                .account_id(account_id)
                .trade_id(TradeId::new("T-VOID-001"))
                .voided_qty(order.quantity())
                .order_side(order.order_side())
                .order_type(order.order_type())
                .last_px(Price::from("1.00000"))
                .currency(instrument.quote_currency())
                .liquidity_side(LiquiditySide::NoLiquiditySide)
                .build(),
        ),
    };

    execution_engine.process(&event);
    msgbus::unsubscribe_order_events(topic.into(), &handler);

    let received = received.borrow();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].client_order_id(), order.client_order_id());
    assert_eq!(received[0].instrument_id(), instrument.id());

    match event_kind {
        InstrumentOrderEventKind::Submitted => {
            assert!(matches!(received[0], OrderEventAny::Submitted(_)));
        }
        InstrumentOrderEventKind::Rejected => {
            assert!(matches!(received[0], OrderEventAny::Rejected(_)));
        }
        InstrumentOrderEventKind::PendingUpdate => {
            assert!(matches!(received[0], OrderEventAny::PendingUpdate(_)));
        }
        InstrumentOrderEventKind::PendingCancel => {
            assert!(matches!(received[0], OrderEventAny::PendingCancel(_)));
        }
        InstrumentOrderEventKind::ModifyDenied => {
            assert!(matches!(received[0], OrderEventAny::ModifyDenied(_)));
            assert_eq!(
                execution_engine
                    .cache()
                    .borrow()
                    .order(&order.client_order_id())
                    .unwrap()
                    .status(),
                OrderStatus::Accepted
            );
        }
        InstrumentOrderEventKind::ModifyRejected => {
            assert!(matches!(received[0], OrderEventAny::ModifyRejected(_)));
        }
        InstrumentOrderEventKind::CancelDenied => {
            assert!(matches!(received[0], OrderEventAny::CancelDenied(_)));
            assert_eq!(
                execution_engine
                    .cache()
                    .borrow()
                    .order(&order.client_order_id())
                    .unwrap()
                    .status(),
                OrderStatus::Accepted
            );
        }
        InstrumentOrderEventKind::CancelRejected => {
            assert!(matches!(received[0], OrderEventAny::CancelRejected(_)));
        }
        InstrumentOrderEventKind::FillVoided => {
            assert!(matches!(received[0], OrderEventAny::FillVoided(_)));
        }
    }
}

#[rstest]
#[case::submitted(&[], OrderStatus::Submitted, false)]
#[case::accepted(&[OrderStatus::Accepted], OrderStatus::Accepted, false)]
#[case::pending_submitted(&[OrderStatus::PendingCancel], OrderStatus::Submitted, false)]
#[case::pending_accepted(&[OrderStatus::Accepted, OrderStatus::PendingCancel], OrderStatus::Accepted, false)]
#[case::acceptance_overtakes_submitted_cancel(&[OrderStatus::PendingCancel, OrderStatus::Accepted], OrderStatus::Accepted, false)]
#[case::acceptance_overtakes_accepted_cancel(&[OrderStatus::Accepted, OrderStatus::PendingCancel, OrderStatus::Accepted], OrderStatus::Accepted, false)]
#[case::triggered(&[OrderStatus::Accepted, OrderStatus::Triggered], OrderStatus::Triggered, false)]
#[case::partially_filled(&[OrderStatus::Accepted, OrderStatus::PartiallyFilled], OrderStatus::PartiallyFilled, false)]
#[case::pending_triggered(&[OrderStatus::Accepted, OrderStatus::Triggered, OrderStatus::PendingCancel], OrderStatus::Triggered, false)]
#[case::pending_partially_filled(&[OrderStatus::Accepted, OrderStatus::PartiallyFilled, OrderStatus::PendingCancel], OrderStatus::PartiallyFilled, false)]
#[case::fill_overtakes_cancel(&[OrderStatus::Accepted, OrderStatus::PendingCancel, OrderStatus::PartiallyFilled], OrderStatus::PartiallyFilled, false)]
#[case::pending_update_accepted_updated(&[OrderStatus::Accepted, OrderStatus::PendingUpdate], OrderStatus::PendingUpdate, false)]
#[case::pending_update_accepted_rejected(&[OrderStatus::Accepted, OrderStatus::PendingUpdate], OrderStatus::PendingUpdate, true)]
#[case::pending_update_triggered_updated(&[OrderStatus::Accepted, OrderStatus::Triggered, OrderStatus::PendingUpdate], OrderStatus::PendingUpdate, false)]
#[case::pending_update_triggered_rejected(&[OrderStatus::Accepted, OrderStatus::Triggered, OrderStatus::PendingUpdate], OrderStatus::PendingUpdate, true)]
#[case::pending_update_partially_filled_updated(&[OrderStatus::Accepted, OrderStatus::PartiallyFilled, OrderStatus::PendingUpdate], OrderStatus::PendingUpdate, false)]
#[case::pending_update_partially_filled_rejected(&[OrderStatus::Accepted, OrderStatus::PartiallyFilled, OrderStatus::PendingUpdate], OrderStatus::PendingUpdate, true)]
fn test_process_cancel_rejected_publishes_event(
    mut execution_engine: ExecutionEngine,
    #[case] statuses: &[OrderStatus],
    #[case] expected_status: OrderStatus,
    #[case] modify_rejected: bool,
) {
    let account_id = AccountId::test_default();
    let venue_order_id = VenueOrderId::from("V-001");

    let order_type = if statuses.contains(&OrderStatus::Triggered) {
        OrderType::StopLimit
    } else {
        OrderType::Market
    };

    let (instrument, order) = prepare_initialized_order_with_account(
        &execution_engine,
        CashAccount::default().into(),
        order_type,
    );
    execution_engine.process(&TestOrderEventStubs::submitted(&order, account_id));

    for status in statuses {
        let cached = cached_order_or(&execution_engine, &order);

        let event = match status {
            OrderStatus::Accepted => {
                TestOrderEventStubs::accepted(&order, account_id, venue_order_id)
            }
            OrderStatus::Triggered => OrderEventAny::Triggered(
                OrderTriggeredSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(instrument.id())
                    .client_order_id(order.client_order_id())
                    .account_id(account_id)
                    .venue_order_id(venue_order_id)
                    .build(),
            ),
            OrderStatus::PartiallyFilled => OrderEventAny::Filled(
                OrderFilledSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(instrument.id())
                    .client_order_id(order.client_order_id())
                    .account_id(account_id)
                    .venue_order_id(venue_order_id)
                    .order_side(order.order_side())
                    .order_type(order_type)
                    .last_qty(Quantity::from(40_000))
                    .last_px(Price::from("1.00000"))
                    .currency(instrument.quote_currency())
                    .build(),
            ),
            OrderStatus::PendingUpdate => OrderEventAny::PendingUpdate(build_order_pending_update(
                order.trader_id(),
                order.strategy_id(),
                instrument.id(),
                order.client_order_id(),
                account_id,
                cached.venue_order_id(),
            )),
            OrderStatus::PendingCancel => OrderEventAny::PendingCancel(build_order_pending_cancel(
                order.trader_id(),
                order.strategy_id(),
                instrument.id(),
                order.client_order_id(),
                account_id,
                cached.venue_order_id(),
            )),
            _ => panic!("Unsupported setup status: {status}"),
        };

        execution_engine.process(&event);

        let expected = if *status == OrderStatus::PartiallyFilled
            && cached.status() == OrderStatus::PendingCancel
        {
            OrderStatus::PendingCancel
        } else {
            *status
        };

        assert_eq!(
            cached_order_or(&execution_engine, &order).status(),
            expected
        );
    }

    let before_rejection = cached_order_or(&execution_engine, &order);

    let order_topic = switchboard::get_event_order_topic(order.strategy_id());
    let cancel_topic = switchboard::get_order_cancel_rejected_topic(instrument.id());

    let subscriptions = [order_topic, cancel_topic].map(|topic| {
        let received = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));

        let handler = TypedHandler::from({
            let received = received.clone();
            move |event: &OrderEventAny| received.borrow_mut().push(event.clone())
        });

        msgbus::subscribe_order_events(topic.into(), handler.clone(), None);
        (topic, received, handler)
    });

    let event = OrderEventAny::CancelRejected(build_order_cancel_rejected(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        account_id,
        before_rejection.venue_order_id(),
    ));

    execution_engine.process(&event);

    for (topic, received, handler) in subscriptions {
        msgbus::unsubscribe_order_events(topic.into(), &handler);
        assert_eq!(received.borrow().as_slice(), std::slice::from_ref(&event));
    }

    let cached = cached_order_or(&execution_engine, &order);
    assert_eq!(cached.status(), expected_status);
    assert_eq!(cached.previous_status(), before_rejection.previous_status());
    assert_eq!(cached.quantity(), before_rejection.quantity());
    assert_eq!(cached.filled_qty(), before_rejection.filled_qty());
    assert_eq!(cached.leaves_qty(), before_rejection.leaves_qty());
    assert_eq!(cached.venue_order_id(), before_rejection.venue_order_id());
    assert_eq!(cached.events().len(), before_rejection.events().len() + 1);
    assert_eq!(cached.last_event(), &event);

    if expected_status == OrderStatus::Submitted {
        execution_engine.process(&TestOrderEventStubs::accepted(
            &order,
            account_id,
            venue_order_id,
        ));
        assert_eq!(
            cached_order_or(&execution_engine, &order).status(),
            OrderStatus::Accepted
        );
    }

    if expected_status == OrderStatus::PendingUpdate {
        let resolution = if modify_rejected {
            OrderEventAny::ModifyRejected(build_order_modify_rejected(
                order.trader_id(),
                order.strategy_id(),
                instrument.id(),
                order.client_order_id(),
                account_id,
                Some(venue_order_id),
            ))
        } else {
            OrderEventAny::Updated(build_order_updated(
                order.trader_id(),
                order.strategy_id(),
                instrument.id(),
                order.client_order_id(),
                Quantity::from(80_000),
                Some(venue_order_id),
                Some(account_id),
                order.price(),
                order.trigger_price(),
                None,
                false,
            ))
        };

        execution_engine.process(&resolution);

        let resolved = cached_order_or(&execution_engine, &order);
        assert_eq!(
            resolved.status(),
            before_rejection.previous_status().unwrap()
        );
        assert_eq!(
            resolved.previous_status(),
            before_rejection.previous_status()
        );
        assert_eq!(
            resolved.quantity(),
            if modify_rejected {
                before_rejection.quantity()
            } else {
                Quantity::from(80_000)
            }
        );
        assert_eq!(resolved.filled_qty(), before_rejection.filled_qty());
        assert_eq!(
            resolved.leaves_qty(),
            resolved.quantity() - resolved.filled_qty()
        );
        assert_eq!(resolved.venue_order_id(), Some(venue_order_id));
    }

    let cancellable = cached_order_or(&execution_engine, &order);
    assert_eq!(cancellable.venue_order_id(), Some(venue_order_id));
    execution_engine.process(&OrderEventAny::PendingCancel(build_order_pending_cancel(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        account_id,
        Some(venue_order_id),
    )));
    execution_engine.process(&TestOrderEventStubs::canceled(
        &cancellable,
        account_id,
        Some(venue_order_id),
    ));

    assert_eq!(
        cached_order_or(&execution_engine, &order).status(),
        OrderStatus::Canceled,
    );
}

fn prepare_accepted_order(execution_engine: &mut ExecutionEngine) -> (InstrumentAny, OrderAny) {
    prepare_accepted_order_with_account(execution_engine, CashAccount::default().into())
}

fn prepare_initialized_market_order_with_account(
    execution_engine: &ExecutionEngine,
    account: AccountAny,
) -> (InstrumentAny, OrderAny) {
    prepare_initialized_order_with_account(execution_engine, account, OrderType::Market)
}

fn prepare_initialized_order_with_account(
    execution_engine: &ExecutionEngine,
    account: AccountAny,
    order_type: OrderType,
) -> (InstrumentAny, OrderAny) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = InstrumentAny::from(audusd_sim());

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account)
        .unwrap();

    let order = OrderTestBuilder::new(order_type)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .trigger_price(Price::from("1.00000"))
        .trigger_type(TriggerType::LastPrice)
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    (instrument, order)
}

fn prepare_accepted_order_with_account(
    execution_engine: &mut ExecutionEngine,
    account: AccountAny,
) -> (InstrumentAny, OrderAny) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = InstrumentAny::from(audusd_sim());

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account)
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&submitted);

    let accepted = TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&accepted);

    let order = cached_order_or(execution_engine, &order);
    (instrument, order)
}

fn prepare_order_targeting_cached_position(
    execution_engine: &mut ExecutionEngine,
    instrument_id: InstrumentId,
    account_id: AccountId,
    strategy_id: StrategyId,
    side: OrderSide,
    quantity: Quantity,
) -> (Position, OrderAny) {
    let position = stub_position_long(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(position.trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-TARGET-CACHED-POSITION"))
        .side(side)
        .quantity(quantity)
        .build();

    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.add_instrument(audusd_sim().into()).unwrap();
        cache.add_instrument(gbpusd_sim().into()).unwrap();
        cache
            .add_account(cash_account_for(account_id).into())
            .unwrap();
        cache.add_position(&position, OmsType::Netting).unwrap();
        cache
            .add_order(
                order.clone(),
                Some(position.id),
                Some(ClientId::from("STUB")),
                true,
            )
            .unwrap();
    }

    execution_engine.process(&TestOrderEventStubs::submitted(&order, account_id));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        account_id,
        VenueOrderId::from("V-TARGET-CACHED-POSITION"),
    ));

    let order = cached_order_or(execution_engine, &order);
    (position, order)
}

fn prepare_submitted_limit_order_with_account(
    execution_engine: &mut ExecutionEngine,
    account: AccountAny,
) -> (InstrumentAny, OrderAny) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = InstrumentAny::from(audusd_sim());

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account)
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("1.00000").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&submitted);

    (instrument, order)
}

fn build_portfolio_non_fill_event(
    event_kind: PortfolioNonFillEventKind,
    instrument: &InstrumentAny,
    order: &OrderAny,
    account_id: AccountId,
) -> OrderEventAny {
    match event_kind {
        PortfolioNonFillEventKind::Accepted => {
            TestOrderEventStubs::accepted(order, account_id, VenueOrderId::from("V-001"))
        }
        PortfolioNonFillEventKind::Canceled => {
            TestOrderEventStubs::canceled(order, account_id, Some(VenueOrderId::from("V-001")))
        }
        PortfolioNonFillEventKind::Expired => OrderEventAny::Expired(build_order_expired(
            order.trader_id(),
            order.strategy_id(),
            instrument.id(),
            order.client_order_id(),
            VenueOrderId::from("V-001"),
            account_id,
        )),
        PortfolioNonFillEventKind::Rejected => OrderEventAny::Rejected(build_order_rejected(
            order.trader_id(),
            order.strategy_id(),
            instrument.id(),
            order.client_order_id(),
            account_id,
        )),
        PortfolioNonFillEventKind::Updated => OrderEventAny::Updated(build_order_updated(
            order.trader_id(),
            order.strategy_id(),
            instrument.id(),
            order.client_order_id(),
            order.quantity(),
            Some(VenueOrderId::from("V-001")),
            Some(account_id),
            Some(Price::from_str("1.10000").unwrap()),
            None,
            None,
            false,
        )),
    }
}

#[rstest]
fn test_submit_bracket_order_list_with_all_duplicate_client_order_id_logs_does_not_submit(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    let submitted_order_ids = stub_client.submitted_order_ids();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let entry = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let stop_loss = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-002-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from_str("0.50000").unwrap())
        .build();

    let take_profit = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-003-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("1.00000").unwrap())
        .build();

    let orders = [entry.clone(), stop_loss.clone(), take_profit.clone()];
    let order_list = OrderList::new(
        OrderListId::from("1"),
        instrument.id,
        strategy_id,
        vec![
            entry.client_order_id(),
            stop_loss.client_order_id(),
            take_profit.client_order_id(),
        ],
        UnixNanos::default(),
    );

    let submit_order_list = SubmitOrderList {
        trader_id,
        client_id: Some(ClientId::from("STUB")),
        strategy_id,
        instrument_id: instrument.id,
        order_list,
        order_inits: orders.iter().map(|o| o.init_event().clone()).collect(),
        exec_algorithm_id: None,
        position_id: None,
        params: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };

    // Insert orders into cache (simulating what the strategy does)
    for order in &orders {
        execution_engine
            .cache()
            .borrow_mut()
            .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
            .unwrap();
    }

    execution_engine.execute(TradingCommand::SubmitOrderList(submit_order_list.clone()));
    let entry_submitted = TestOrderEventStubs::submitted(&entry, AccountId::test_default());
    execution_engine.process(&entry_submitted);

    let stop_loss_submitted = TestOrderEventStubs::submitted(&stop_loss, AccountId::test_default());
    execution_engine.process(&stop_loss_submitted);

    let take_profit_submitted =
        TestOrderEventStubs::submitted(&take_profit, AccountId::test_default());
    execution_engine.process(&take_profit_submitted);

    execution_engine.execute(TradingCommand::SubmitOrderList(submit_order_list));

    let cache = execution_engine.cache().borrow();
    for order in &orders {
        let cached_order = cache
            .order(&order.client_order_id())
            .expect("Bracket order should exist after duplicate command");
        assert_eq!(cached_order.status(), OrderStatus::Submitted);
        assert_eq!(cached_order.event_count(), 2);
    }

    assert_eq!(
        submitted_order_ids.borrow().as_slice(),
        &[
            entry.client_order_id(),
            stop_loss.client_order_id(),
            take_profit.client_order_id(),
        ],
    );
}

#[rstest]
fn test_submit_order_successfully_processes_and_caches_order(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::from("TEST-ACCOUNT"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );

    let submitted_order_ids = stub_client.submitted_order_ids();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let cache = execution_engine.cache().borrow();
    let cached_order = cache
        .order(&order.client_order_id())
        .expect("Order should be retrievable from cache");
    assert_eq!(cached_order.trader_id(), trader_id);
    assert_eq!(cached_order.strategy_id(), strategy_id);
    assert_eq!(cached_order.instrument_id(), instrument.id);
    assert_eq!(cached_order.quantity(), Quantity::from(100_000));
    assert_eq!(cached_order.status(), OrderStatus::Initialized);
    assert_eq!(cached_order.event_count(), 1);
    assert_eq!(
        cache.client_id(&order.client_order_id()).copied(),
        Some(ClientId::from("STUB")),
    );
    assert_eq!(
        submitted_order_ids.borrow().as_slice(),
        &[order.client_order_id()],
    );
}

#[rstest]
fn test_submit_order_denies_when_client_does_not_handle_instrument_venue(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = futures_contract_xcme();
    let client_id = ClientId::from("IB");

    let stub_client = StubExecutionClient::new(
        client_id,
        AccountId::from("IB-001"),
        Venue::from("IB"),
        OmsType::Netting,
        None,
    );
    let submitted_order_ids = stub_client.submitted_order_ids();

    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(1))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(client_id), true)
        .unwrap();

    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(client_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let cache = execution_engine.cache().borrow();
    let cached_order = cache
        .order(&order.client_order_id())
        .expect("Order should be retrievable from cache");
    assert_eq!(cached_order.status(), OrderStatus::Denied);
    if let OrderEventAny::Denied(denied) = cached_order.last_event() {
        assert_eq!(
            denied.reason,
            "CLIENT_VENUE_MISMATCH: client_id=IB, order_venue=XCME, client_venue=IB",
        );
    } else {
        panic!("Expected OrderDenied event");
    }
    assert!(submitted_order_ids.borrow().is_empty());
}

#[rstest]
fn test_submit_order_list_denies_when_client_does_not_handle_instrument_venue(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = futures_contract_xcme();
    let client_id = ClientId::from("IB");

    let stub_client = StubExecutionClient::new(
        client_id,
        AccountId::from("IB-001"),
        Venue::from("IB"),
        OmsType::Netting,
        None,
    );
    let submitted_order_ids = stub_client.submitted_order_ids();

    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let entry = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-VENUE-MISMATCH-001"))
        .quantity(Quantity::from(1))
        .build();

    let stop_loss = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-VENUE-MISMATCH-002"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(1))
        .trigger_price(Price::from("4000.00"))
        .build();

    let orders = [entry, stop_loss];
    for order in &orders {
        execution_engine
            .cache()
            .borrow_mut()
            .add_order(order.clone(), None, Some(client_id), true)
            .unwrap();
    }

    let order_list = OrderList::new(
        OrderListId::from("L-VENUE-MISMATCH"),
        instrument.id,
        strategy_id,
        orders.iter().map(|order| order.client_order_id()).collect(),
        UnixNanos::default(),
    );

    let submit_order_list = SubmitOrderList {
        trader_id,
        client_id: Some(client_id),
        strategy_id,
        instrument_id: instrument.id,
        order_list,
        order_inits: orders
            .iter()
            .map(|order| order.init_event().clone())
            .collect(),
        exec_algorithm_id: None,
        position_id: None,
        params: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::SubmitOrderList(submit_order_list));

    let cache = execution_engine.cache().borrow();
    for order in &orders {
        let cached_order = cache
            .order(&order.client_order_id())
            .expect("Order should be retrievable from cache");
        assert_eq!(cached_order.status(), OrderStatus::Denied);
        if let OrderEventAny::Denied(denied) = cached_order.last_event() {
            assert_eq!(
                denied.reason,
                "CLIENT_VENUE_MISMATCH: client_id=IB, order_venue=XCME, client_venue=IB",
            );
        } else {
            panic!("Expected OrderDenied event");
        }
    }
    assert!(submitted_order_ids.borrow().is_empty());
}

#[rstest]
fn test_submit_order_routes_to_default_client_when_no_client_id(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = futures_contract_xcme();
    let client = StubExecutionClient::new(
        ClientId::from("IB"),
        AccountId::from("IB-001"),
        Venue::from("IB"),
        OmsType::Netting,
        None,
    )
    .with_handles_all_order_venues();
    let submitted_order_ids = client.submitted_order_ids();
    execution_engine.register_default_client(Box::new(client));

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(10))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, true)
        .unwrap();

    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    assert_eq!(
        submitted_order_ids.borrow().as_slice(),
        &[order.client_order_id()],
    );
    assert_eq!(
        execution_engine
            .cache()
            .borrow()
            .client_id(&order.client_order_id())
            .copied(),
        Some(ClientId::from("IB")),
    );
}

#[rstest]
fn test_submit_order_allows_routing_broker_for_exchange_mic_venue(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = futures_contract_xcme();
    let client_id = ClientId::from("IB");

    let stub_client = StubExecutionClient::new(
        client_id,
        AccountId::from("IB-001"),
        Venue::from("IB"),
        OmsType::Netting,
        None,
    )
    .with_handles_all_order_venues();
    let submitted_order_ids = stub_client.submitted_order_ids();

    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(1))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(client_id), true)
        .unwrap();

    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(client_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let cache = execution_engine.cache().borrow();
    let cached_order = cache
        .order(&order.client_order_id())
        .expect("Order should be retrievable from cache");
    assert_eq!(cached_order.status(), OrderStatus::Initialized);
    assert_eq!(
        cached_order.instrument_id(),
        InstrumentId::from("ESM6.XCME")
    );
    assert_eq!(
        submitted_order_ids.borrow().as_slice(),
        &[order.client_order_id()],
    );
}

#[rstest]
fn test_submit_order_denies_when_client_submit_fails(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let client_id = ClientId::from("SIM_CLIENT");

    let stub_client = StubExecutionClient::new(
        client_id,
        AccountId::from("SIM-001"),
        instrument.id.venue,
        OmsType::Netting,
        None,
    )
    .with_submit_order_error("transport closed");
    let submitted_order_ids = stub_client.submitted_order_ids();

    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-SUBMIT-FAIL-001"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(client_id), true)
        .unwrap();

    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(client_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let cache = execution_engine.cache().borrow();
    let cached_order = cache
        .order(&order.client_order_id())
        .expect("Order should be retrievable from cache");
    assert_eq!(cached_order.status(), OrderStatus::Denied);
    if let OrderEventAny::Denied(denied) = cached_order.last_event() {
        assert_eq!(denied.reason, "SUBMIT_FAILED: transport closed");
    } else {
        panic!("Expected OrderDenied event");
    }
    assert!(submitted_order_ids.borrow().is_empty());
}

#[rstest]
fn test_submit_order_with_cleared_cache_logs_error(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));
    assert!(
        execution_engine
            .cache()
            .borrow()
            .order_exists(&order.client_order_id()),
        "Order should be added to cache after submission"
    );

    // Clear the cache (equivalent to self.cache.reset() in Python)
    execution_engine.cache().borrow_mut().reset();
    assert!(
        !execution_engine
            .cache()
            .borrow()
            .order_exists(&order.client_order_id()),
        "Order should no longer exist in cache after clearing"
    );

    let order_accepted_event = TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order_accepted_event);
    assert_eq!(
        order.status(),
        OrderStatus::Initialized,
        "Order status should remain INITIALIZED when cache is cleared"
    );
    assert!(
        !execution_engine
            .cache()
            .borrow()
            .order_exists(&order.client_order_id()),
        "Order should remain absent from cache"
    );
}

#[rstest]
fn test_when_applying_event_to_order_with_invalid_state_trigger_logs(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));
    assert!(
        execution_engine
            .cache()
            .borrow()
            .order_exists(&order.client_order_id()),
        "Order should be added to cache after submission"
    );

    // Try to fill order before it's been accepted (invalid state transition)
    let order_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &order),
        &instrument.into(),
        Some(TradeId::new("E-19700101-000000-001-001")),
        None,
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );

    capture_reconciliation_logs();
    execution_engine.process(&order_filled_event);

    // The engine assigns the netting position ID before attempting the invalid fill
    let OrderEventAny::Filled(mut expected_fill) = order_filled_event.clone() else {
        unreachable!("test fill fixture should produce an OrderFilled event")
    };

    expected_fill.position_id = Some(PositionId::from("AUD/USD.SIM-S-001"));
    let expected_event = OrderEventAny::Filled(expected_fill);

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(cached_order.status(), OrderStatus::Initialized);
    assert_eq!(cached_order.filled_qty(), Quantity::from(0));
    assert_eq!(cached_order.leaves_qty(), Quantity::from(100_000));
    assert_eq!(cached_order.event_count(), 1);
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 0);
    assert_eq!(
        take_reconciliation_logs(),
        vec![(
            Level::Warn,
            format!(
                "InvalidStateTrigger: Invalid order state transition, did not apply {expected_event}"
            ),
        )],
    );
}

#[rstest]
fn test_order_filled_event_when_order_not_found_in_cache_logs(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    assert!(
        !execution_engine
            .cache()
            .borrow()
            .order_exists(&order.client_order_id()),
        "Order should not exist in cache"
    );
    let order_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &order),
        &instrument.into(),
        Some(TradeId::new("E-19700101-000000-001-001")),
        None,
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );

    execution_engine.process(&order_filled_event);
    assert_eq!(
        order.status(),
        OrderStatus::Initialized,
        "Order status should remain INITIALIZED when order not found in cache"
    );
    assert!(
        !execution_engine
            .cache()
            .borrow()
            .order_exists(&order.client_order_id()),
        "Order should still not exist in cache"
    );
}

#[rstest]
fn test_cancel_order_for_already_closed_order_logs_and_does_nothing(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), false)
        .unwrap();

    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    // Submit and process order through full lifecycle to FILLED status
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let order_submitted_event = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&order_submitted_event);

    let order_accepted_event = TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order_accepted_event);

    let order_filled_event = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("E-19700101-000000-001-001"),
        order.order_side(),
        order.order_type(),
        order.quantity(), // Fill the entire order quantity to ensure Filled status
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,                       // position_id
        Some(Money::from("2 USD")), // commission
    ));
    execution_engine.process(&order_filled_event);
    let order_status = {
        let cache = execution_engine.cache().borrow();
        let cached_order = cache
            .order(&order.client_order_id())
            .expect("Order should exist in cache");
        cached_order.status()
    };
    assert_eq!(
        order_status,
        OrderStatus::Filled,
        "Order should be FILLED before cancel attempt"
    );

    // Strategies filter closed orders before this direct engine routing path
    let client_id = ClientId::from("STUB");
    let calls = Rc::new(RefCell::new(Vec::new()));
    execution_engine.deregister_client(client_id).unwrap();
    execution_engine
        .register_client(Box::new(LifecycleExecutionClient {
            requires_authoritative_fills: false,
            client_id,
            error_message: None,
            calls: Rc::clone(&calls),
            connected: true,
        }))
        .unwrap();

    let cancel_order = CancelOrder {
        trader_id,
        client_id: Some(ClientId::from("STUB")),
        strategy_id,
        instrument_id: instrument.id,
        client_order_id: order.client_order_id(),
        venue_order_id: Some(VenueOrderId::from("V-001")),
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    capture_reconciliation_logs();
    execution_engine.execute(TradingCommand::CancelOrder(cancel_order));

    let cache = execution_engine.cache().borrow();
    let cached_order = cache
        .order(&order.client_order_id())
        .expect("Order should still exist in cache");
    assert_eq!(cached_order.status(), OrderStatus::Filled);
    assert_eq!(cached_order.event_count(), 4);
    assert_eq!(*calls.borrow(), vec![(client_id, "cancel")]);
    assert_eq!(take_reconciliation_logs(), vec![]);
}

#[rstest]
#[case::partial_then_complete(vec![40_000, 60_000])]
#[case::complete(vec![100_000])]
fn test_expired_order_receiving_fills_updates_position(
    mut execution_engine: ExecutionEngine,
    #[case] fill_quantities: Vec<u64>,
) {
    let instrument = audusd_sim();
    let account_id = AccountId::test_default();
    let venue_order_id = VenueOrderId::from("V-001");
    let position_id = PositionId::from("AUD/USD.SIM-S-001");
    execution_engine
        .register_client(Box::new(StubExecutionClient::new(
            ClientId::from("STUB"),
            account_id,
            Venue::test_default(),
            OmsType::Netting,
            None,
        )))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.25000"))
        .time_in_force(TimeInForce::Gtd)
        .expire_time(UnixNanos::from(10))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(&order, account_id));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        account_id,
        venue_order_id,
    ));
    let expired = OrderEventAny::Expired(build_order_expired(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        venue_order_id,
        account_id,
    ));
    execution_engine.process(&expired);
    assert_eq!(
        execution_engine
            .cache()
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .status(),
        OrderStatus::Expired
    );

    let mut filled_qty = 0;
    let mut trade_ids = AHashSet::new();
    let mut commission = Money::from("0 USD");

    for (index, quantity) in fill_quantities.into_iter().enumerate() {
        let trade_id = TradeId::from(format!("FILL-{index}").as_str());
        let fee = Money::from("2 USD");
        let fill = OrderEventAny::Filled(build_order_filled(
            order.trader_id(),
            order.strategy_id(),
            instrument.id(),
            order.client_order_id(),
            venue_order_id,
            account_id,
            trade_id,
            order.order_side(),
            order.order_type(),
            Quantity::from(quantity),
            Price::from("1.25000"),
            instrument.quote_currency(),
            LiquiditySide::Maker,
            Some(position_id),
            Some(fee),
        ));
        execution_engine.process(&fill);
        execution_engine.process(&expired);
        execution_engine.process(&expired);
        execution_engine.process(&fill);
        filled_qty += quantity;
        trade_ids.insert(trade_id);
        commission = commission + fee;

        let cache = execution_engine.cache().borrow();
        let cached_order = cache.order(&order.client_order_id()).unwrap();
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        let position = &positions[0];

        let expected_status = if filled_qty == 100_000 {
            OrderStatus::Filled
        } else {
            OrderStatus::Expired
        };

        assert_eq!(cached_order.status(), expected_status);
        assert_eq!(cached_order.events().len(), 4 + 2 * (index + 1));
        assert_eq!(cached_order.last_event(), &expired);
        assert_eq!(cached_order.filled_qty(), Quantity::from(filled_qty));
        assert_eq!(
            cached_order.leaves_qty(),
            Quantity::from(100_000 - filled_qty)
        );
        assert_eq!(cached_order.avg_px(), Some(dec!(1.25)));
        assert_eq!(
            cached_order.commissions().get(&Currency::USD()),
            Some(&commission)
        );
        assert!(cache.is_order_closed(&order.client_order_id()));
        assert!(!cache.is_order_open(&order.client_order_id()));
        assert_eq!(position.id, position_id);
        assert_eq!(position.quantity, Quantity::from(filled_qty));
        assert_eq!(position.commissions(), vec![commission]);
        assert_eq!(position.trade_ids, trade_ids);
    }
}

#[rstest]
fn test_canceled_order_receiving_full_fill_completes_order(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order_submitted_event = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&order_submitted_event);

    let order_accepted_event = TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order_accepted_event);
    let accepted_order = execution_engine
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .map(|o| o.clone())
        .expect("Order should exist in cache");
    assert!(
        accepted_order.venue_order_id().is_some(),
        "Order should have venue_order_id after acceptance"
    );

    let order_canceled_event = TestOrderEventStubs::canceled(
        &order,
        AccountId::test_default(),
        Some(VenueOrderId::from("V-001")), // Must match the accepted event
    );
    execution_engine.process(&order_canceled_event);
    let canceled_order = execution_engine
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .map(|o| o.clone())
        .expect("Order should exist in cache");

    assert_eq!(
        canceled_order.status(),
        OrderStatus::Canceled,
        "Order should be in Canceled status before fill event"
    );

    assert!(
        canceled_order.is_closed(),
        "Order should be closed before fill event"
    );

    let order_filled_event = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"), // Use the same venue_order_id as the accepted event
        AccountId::test_default(),
        TradeId::new("E-19700101-000000-001-001-1"),
        order.order_side(),
        order.order_type(),
        order.quantity(), // last_qty: set to full order quantity to ensure Filled status
        Price::from_str("1.0").unwrap(), // last_px
        instrument.quote_currency(),
        LiquiditySide::Maker,
        Some(PositionId::new("1")),
        Some(Money::from("2 USD")),
    ));

    execution_engine.process(&order_filled_event);
    let cache = execution_engine.cache().borrow();
    let filled_order = cache
        .order(&order.client_order_id())
        .expect("Order should still exist in cache after fill");

    assert_eq!(
        filled_order.status(),
        OrderStatus::Filled,
        "Canceled order should transition to Filled status when receiving fill event"
    );

    assert!(
        filled_order.is_closed(),
        "Order should be closed after being filled"
    );
    assert_eq!(
        filled_order.quantity(),
        Quantity::from(100_000),
        "Order quantity should remain unchanged"
    );

    assert_eq!(
        filled_order.client_order_id(),
        order.client_order_id(),
        "Order client order ID should remain unchanged"
    );
    assert_eq!(filled_order.filled_qty(), Quantity::from(100_000));
    assert_eq!(filled_order.leaves_qty(), Quantity::from(0));
    assert_eq!(
        filled_order.commissions().get(&Currency::USD()).copied(),
        Some(Money::from("2 USD"))
    );
    assert!(cache.is_order_closed(&order.client_order_id()));
    assert!(!cache.is_order_open(&order.client_order_id()));
    let positions = cache.positions(None, None, None, None, None);
    assert_eq!(positions.len(), 1);
    let position = &positions[0];
    assert_eq!(position.quantity, Quantity::from(100_000));
    assert_eq!(position.commissions(), vec![Money::from("2 USD")]);
    assert_eq!(
        position.trade_ids,
        AHashSet::from_iter([TradeId::new("E-19700101-000000-001-001-1")])
    );
}

#[rstest]
fn test_canceled_order_receiving_partial_fill_remains_canceled(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order_submitted_event = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&order_submitted_event);

    let order_accepted_event = TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order_accepted_event);

    let order_canceled_event = TestOrderEventStubs::canceled(
        &order,
        AccountId::test_default(),
        Some(VenueOrderId::from("V-001")), // Must match the accepted event
    );
    execution_engine.process(&order_canceled_event);
    let canceled_order = execution_engine
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .map(|o| o.clone())
        .expect("Order should exist in cache");

    assert_eq!(
        canceled_order.status(),
        OrderStatus::Canceled,
        "Order should be in Canceled status before partial fill event"
    );

    assert!(
        canceled_order.is_closed(),
        "Order should be closed before partial fill event"
    );

    let partial_fill_qty = Quantity::from(50_000); // Half of 100_000
    let partial_fill_event = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"), // Use the same venue_order_id as the accepted event
        AccountId::test_default(),
        TradeId::new("E-19700101-000000-001-001-1"),
        order.order_side(),
        order.order_type(),
        partial_fill_qty,                // Partial fill quantity
        Price::from_str("1.0").unwrap(), // last_px
        instrument.quote_currency(),
        LiquiditySide::Maker,
        Some(PositionId::new("1")),
        Some(Money::from("2 USD")),
    ));

    execution_engine.process(&partial_fill_event);
    let position_id = {
        let cache = execution_engine.cache().borrow();
        let canceled_order = cache
            .order(&order.client_order_id())
            .expect("Order should still exist in cache after partial fill");
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        let position = &positions[0];

        assert_eq!(canceled_order.status(), OrderStatus::Canceled);
        assert!(canceled_order.is_closed());
        assert!(!canceled_order.is_open());
        assert_eq!(canceled_order.filled_qty(), partial_fill_qty);
        assert_eq!(canceled_order.leaves_qty(), Quantity::from(50_000));
        assert_eq!(
            canceled_order.commissions().get(&Currency::USD()).copied(),
            Some(Money::from("2 USD"))
        );
        assert_eq!(canceled_order.quantity(), Quantity::from(100_000));
        assert_eq!(canceled_order.client_order_id(), order.client_order_id());
        assert!(cache.is_order_closed(&order.client_order_id()));
        assert!(!cache.is_order_open(&order.client_order_id()));
        assert_eq!(position.quantity, partial_fill_qty);
        assert_eq!(position.commissions(), vec![Money::from("2 USD")]);
        assert_eq!(
            position.trade_ids,
            AHashSet::from_iter([TradeId::new("E-19700101-000000-001-001-1")])
        );
        position.id
    };

    let final_fill = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("E-19700101-000000-001-001-2"),
        order.order_side(),
        order.order_type(),
        Quantity::from(50_000),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        Some(position_id),
        Some(Money::from("3 USD")),
    ));
    execution_engine.process(&final_fill);

    let cache = execution_engine.cache().borrow();
    let filled_order = cache.order(&order.client_order_id()).unwrap();
    let position = cache.position(&position_id).unwrap();
    assert_eq!(filled_order.status(), OrderStatus::Filled);
    assert_eq!(filled_order.filled_qty(), Quantity::from(100_000));
    assert_eq!(filled_order.leaves_qty(), Quantity::from(0));
    assert_eq!(
        filled_order.commissions().get(&Currency::USD()).copied(),
        Some(Money::from("5 USD"))
    );
    assert!(cache.is_order_closed(&order.client_order_id()));
    assert!(!cache.is_order_open(&order.client_order_id()));
    assert_eq!(position.quantity, Quantity::from(100_000));
    assert_eq!(position.commissions(), vec![Money::from("5 USD")]);
    assert_eq!(
        position.trade_ids,
        AHashSet::from_iter([
            TradeId::new("E-19700101-000000-001-001-1"),
            TradeId::new("E-19700101-000000-001-001-2")
        ])
    );
}

#[rstest]
fn test_process_event_with_no_venue_order_id_logs_and_does_nothing(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::from("TEST-ACCOUNT"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("1.0").unwrap())
        .emulation_trigger(TriggerType::BidAsk)
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order_submitted_event =
        TestOrderEventStubs::submitted(&order, AccountId::from("TEST-ACCOUNT"));
    execution_engine.process(&order_submitted_event);

    let different_client_order_id = ClientOrderId::from("DIFFERENT-ORDER-ID");
    let order_canceled_event = OrderEventAny::Canceled(build_order_canceled(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        different_client_order_id, // Different client order ID
        None,                      // venue_order_id - this is the key: no venue_order_id
        None,                      // account_id
    ));
    execution_engine.process(&order_canceled_event);
    let cache = execution_engine.cache().borrow();
    let order_after = cache
        .order(&order.client_order_id())
        .expect("Order should exist in cache");

    assert_eq!(
        order_after.status(),
        OrderStatus::Submitted,
        "Order should remain in Submitted status when event has no venue_order_id"
    );
}

#[rstest]
fn test_modify_order_for_already_closed_order_logs_and_does_nothing(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::from("TEST-ACCOUNT"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );

    let modified_order_ids = stub_client.modified_order_ids();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from_str("0.85101").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order_submitted_event =
        TestOrderEventStubs::submitted(&order, AccountId::from("TEST-ACCOUNT"));
    execution_engine.process(&order_submitted_event);

    let order_accepted_event = TestOrderEventStubs::accepted(
        &order,
        AccountId::from("TEST-ACCOUNT"),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order_accepted_event);

    let order_filled_event = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::from("TEST-ACCOUNT"),
        TradeId::new("E-19700101-000000-001-001-1"),
        order.order_side(),
        order.order_type(),
        order.quantity(), // Full fill
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        Some(PositionId::new("1")),
        Some(Money::from("2 USD")),
    ));
    execution_engine.process(&order_filled_event);
    let filled_order = execution_engine
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .map(|o| o.clone())
        .expect("Order should exist in cache");

    assert_eq!(
        filled_order.status(),
        OrderStatus::Filled,
        "Order should be in Filled status before modify attempt"
    );

    assert!(
        filled_order.is_closed(),
        "Order should be closed before modify attempt"
    );

    let modify_order = ModifyOrder {
        trader_id,
        client_id: Some(ClientId::from("STUB")),
        strategy_id,
        instrument_id: instrument.id,
        client_order_id: order.client_order_id(),
        venue_order_id: order.venue_order_id(),
        quantity: Some(Quantity::from(200_000)), // Try to modify quantity
        price: None,                             // No price change
        trigger_price: order.trigger_price(),    // Keep same trigger price
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    capture_reconciliation_logs();
    execution_engine.execute(TradingCommand::ModifyOrder(modify_order));

    let cache = execution_engine.cache().borrow();
    let cached_order = cache
        .order(&order.client_order_id())
        .expect("Order should still exist in cache");
    assert_eq!(cached_order.status(), OrderStatus::Filled);
    assert_eq!(cached_order.quantity(), Quantity::from(100_000));
    assert_eq!(cached_order.event_count(), 4);
    assert_eq!(
        modified_order_ids.borrow().as_slice(),
        &[order.client_order_id()],
    );
    assert_eq!(take_reconciliation_logs(), vec![]);
}

#[rstest]
fn test_handle_order_event_with_different_client_order_id_but_matching_venue_order_id_fails_to_apply(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::from("TEST-ACCOUNT"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order_submitted_event =
        TestOrderEventStubs::submitted(&order, AccountId::from("TEST-ACCOUNT"));
    execution_engine.process(&order_submitted_event);

    let order_accepted_event = TestOrderEventStubs::accepted(
        &order,
        AccountId::from("TEST-ACCOUNT"),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order_accepted_event);

    let different_venue_order_id = VenueOrderId::from("DIFFERENT-V-001"); // Different venue order ID
    let order_canceled_event = OrderEventAny::Canceled(build_order_canceled(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),        // Same client order ID
        Some(different_venue_order_id), // Different venue_order_id
        Some(AccountId::from("TEST-ACCOUNT")),
    ));
    execution_engine.process(&order_canceled_event);
    let cache = execution_engine.cache().borrow();
    let order_after = cache
        .order(&order.client_order_id())
        .expect("Order should exist in cache");

    assert_eq!(
        order_after.status(),
        OrderStatus::Canceled,
        "Order should be canceled when client_order_id matches"
    );
}

#[rstest]
fn test_handle_order_event_with_random_client_order_id_and_order_id_not_cached(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::from("TEST-ACCOUNT"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order_submitted_event =
        TestOrderEventStubs::submitted(&order, AccountId::from("TEST-ACCOUNT"));
    execution_engine.process(&order_submitted_event);

    let order_accepted_event = TestOrderEventStubs::accepted(
        &order,
        AccountId::from("TEST-ACCOUNT"),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order_accepted_event);

    let random_client_order_id = ClientOrderId::from("web_001"); // Random ID from web UI
    let random_venue_order_id = VenueOrderId::from("RANDOM_001"); // Random venue order ID
    let order_canceled_event = OrderEventAny::Canceled(build_order_canceled(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        random_client_order_id,      // Random client order ID
        Some(random_venue_order_id), // Random venue order ID
        Some(AccountId::from("TEST-ACCOUNT")),
    ));
    execution_engine.process(&order_canceled_event);
    let cache = execution_engine.cache().borrow();
    let order_after = cache
        .order(&order.client_order_id())
        .expect("Order should exist in cache");

    assert_eq!(
        order_after.status(),
        OrderStatus::Accepted,
        "Order should remain in Accepted status when event has random IDs"
    );
}

#[rstest]
fn test_handle_duplicate_order_events_logs_error_and_does_not_apply(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::from("TEST-ACCOUNT"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order_submitted_event =
        TestOrderEventStubs::submitted(&order, AccountId::from("TEST-ACCOUNT"));
    execution_engine.process(&order_submitted_event);

    let order_accepted_event = TestOrderEventStubs::accepted(
        &order,
        AccountId::from("TEST-ACCOUNT"),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order_accepted_event);

    let venue_order_id = VenueOrderId::from("V-001"); // Use the same venue_order_id as the accepted event
    let order_canceled_event = OrderEventAny::Canceled(build_order_canceled(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(), // Same client order ID
        Some(venue_order_id),    // Matching venue_order_id
        Some(AccountId::from("TEST-ACCOUNT")),
    ));

    execution_engine.process(&order_canceled_event);
    execution_engine.process(&order_canceled_event); // Duplicate event
    let cache = execution_engine.cache().borrow();
    let order_after = cache
        .order(&order.client_order_id())
        .expect("Order should exist in cache");

    assert_eq!(
        order_after.status(),
        OrderStatus::Canceled,
        "Order should be canceled when found by venue_order_id"
    );

    assert_eq!(
        order_after.event_count(),
        4, // Initialized + Submitted + Accepted + Canceled
        "Order should have correct event count"
    );
}

#[rstest]
fn test_handle_order_fill_event_with_no_position_id_correctly_handles_fill(
    mut execution_engine: ExecutionEngine,
    #[values(false, true)] load_from_database: bool,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .build();

    // Perform setup operations sequentially with explicit borrow management
    let (database, database_control) = FailNthAddOrderDatabase::create();
    database_control.set_instruments([instrument.clone().into()]);
    execution_engine
        .cache()
        .borrow_mut()
        .set_database(Box::new(database));

    if !load_from_database {
        execution_engine
            .cache()
            .borrow_mut()
            .add_instrument(instrument.clone().into())
            .unwrap();
    }

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order_submitted_event = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&order_submitted_event);

    let order_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &order),
        &instrument.clone().into(),
        Some(TradeId::new("E-19700101-000000-001-001")), // Provide unique trade_id
        None,                                            // position_id
        None,                                            // last_px
        None,                                            // last_qty
        None,                                            // liquidity_side
        None,                                            // commission
        None,                                            // ts_filled_ns
        Some(AccountId::test_default()),                 // account_id
    );

    execution_engine.process(&order_filled_event);
    let cache = execution_engine.cache().borrow();
    let position_ids = cache.position_ids(None, None, None, None);
    assert_eq!(position_ids.len(), 1, "Should have exactly one position");

    // Get the actual position ID that was created
    let actual_position_id = position_ids
        .iter()
        .next()
        .expect("Should have one position ID");

    // The test comment says "no position_id correctly handles fill" so the position ID
    // should be generated automatically. Verify the position was created correctly
    let position = cache
        .position(actual_position_id)
        .expect("Position should exist");

    assert!(position.is_open(), "Position should be open");

    assert!(!position.is_closed(), "Position should not be closed");

    assert_eq!(
        position.strategy_id, strategy_id,
        "Position should have correct strategy ID"
    );

    assert_eq!(
        position.instrument_id, instrument.id,
        "Position should have correct instrument ID"
    );

    assert_eq!(
        cache.positions_total_count(None, None, None, None, None),
        1,
        "Total position count should be 1"
    );

    assert_eq!(
        cache.positions_open_count(None, None, None, None, None),
        1,
        "Open position count should be 1"
    );

    assert_eq!(
        cache.positions_closed_count(None, None, None, None, None),
        0,
        "Closed position count should be 0"
    );
    assert_eq!(
        database_control.instrument_loads(),
        if load_from_database {
            vec![instrument.id]
        } else {
            vec![]
        }
    );
}

#[rstest]
fn test_handle_hedging_fill_generates_position_id_from_runtime_strategy_tag(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::from("ExampleStrategy-XNAS-T01");
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Hedging,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-T01-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order_submitted_event = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&order_submitted_event);

    let order_accepted_event = TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order_accepted_event);

    let order_filled_event = OrderEventAny::Filled(build_order_filled(
        trader_id,
        strategy_id,
        instrument.id,
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("E-19700101-000000-001-T01-1"),
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        Some(Money::from("2 USD")),
    ));
    execution_engine.process(&order_filled_event);

    let expected_position_id = PositionId::from("P-19700101-000000-001-T01-1");
    let cache = execution_engine.cache().borrow();
    let position_ids = cache.position_ids(None, None, None, None);
    assert!(
        position_ids.contains(&expected_position_id),
        "Expected {expected_position_id}, found {position_ids:?}"
    );

    let position = cache
        .position(&expected_position_id)
        .expect("Position should use the final runtime strategy tag");

    assert_eq!(position.strategy_id, strategy_id);
    assert_eq!(position.id, expected_position_id);
}

#[rstest]
fn test_handle_order_fill_event(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    {
        let account = CashAccount::default();
        execution_engine
            .cache()
            .borrow_mut()
            .add_account(account.into())
            .unwrap();
    }

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let expected_position_id = PositionId::from(format!("{}-{}", instrument.id, strategy_id));

    let position = Position::new(
        &instrument.clone().into(),
        build_order_filled(
            order.trader_id(),
            order.strategy_id(),
            instrument.id(),
            order.client_order_id(),
            VenueOrderId::from("V-001"),
            AccountId::test_default(),
            TradeId::new("E-19700101-000000-001-001-0"), // Different trade ID
            order.order_side(),
            order.order_type(),
            order.quantity(),
            Price::from_str("1.0").unwrap(),
            instrument.quote_currency(),
            LiquiditySide::Maker,
            Some(expected_position_id),
            Some(Money::from("2 USD")),
        ),
    );

    execution_engine
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    let order_filled_event = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("E-19700101-000000-001-001-1"),
        order.order_side(),
        order.order_type(),
        Quantity::from(50_000),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        Some(expected_position_id), // ← Provide the position_id here
        Some(Money::from("2 USD")),
    ));

    execution_engine.process(&order_filled_event);
    let cache = execution_engine.cache().borrow();

    println!("Filtering parameters:");
    println!("  Venue: {:?}", Venue::test_default());
    println!("  Instrument ID: {:?}", instrument.id);
    println!("  Strategy ID: {strategy_id:?}");
    println!("  Expected Position ID: {expected_position_id:?}");

    // Also check what the position actually contains:
    let position = cache
        .position(&expected_position_id)
        .expect("Position should exist");
    println!("  Position venue: {:?}", position.instrument_id.venue);
    println!("  Position instrument: {:?}", position.instrument_id);
    println!("  Position strategy: {:?}", position.strategy_id);
    assert!(
        cache
            .position_open_ids(None, None, None, None)
            .contains(&expected_position_id),
        "Position should be in open IDs (unfiltered)"
    );

    assert!(
        cache.is_position_open(&expected_position_id),
        "Position should be open"
    );

    assert!(
        !cache.is_position_closed(&expected_position_id),
        "Position should not be closed"
    );

    let position = cache
        .position(&expected_position_id)
        .expect("Position should be retrievable");

    assert_eq!(
        position.id, expected_position_id,
        "Position should have correct ID"
    );

    assert!(
        cache
            .position_ids(None, None, None, None)
            .contains(&expected_position_id),
        "Position ID should be in position IDs list"
    );

    assert!(
        !cache
            .position_closed_ids(
                Some(&Venue::test_default()),
                Some(&instrument.id),
                Some(&strategy_id),
                None
            )
            .contains(&expected_position_id),
        "Position should not be in closed IDs for strategy"
    );

    assert!(
        !cache
            .position_closed_ids(None, None, None, None)
            .contains(&expected_position_id),
        "Position should not be in closed IDs"
    );

    assert!(
        cache
            .position_open_ids(
                Some(&Venue::test_default()),
                Some(&instrument.id),
                Some(&strategy_id),
                None
            )
            .contains(&expected_position_id),
        "Position should be in open IDs for strategy"
    );

    assert!(
        cache
            .position_open_ids(None, None, None, None)
            .contains(&expected_position_id),
        "Position should be in open IDs"
    );

    assert_eq!(
        cache.positions_total_count(None, None, None, None, None),
        1,
        "Total position count should be 1"
    );

    assert_eq!(
        cache.positions_open_count(None, None, None, None, None),
        1,
        "Open position count should be 1"
    );

    assert_eq!(
        cache.positions_closed_count(None, None, None, None, None),
        0,
        "Closed position count should be 0"
    );
}

#[rstest]
fn test_handle_order_fill_event_skips_duplicate_fill(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&submitted);

    let fill = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("E-19700101-000000-001-001-1"),
        order.order_side(),
        order.order_type(),
        Quantity::from(50_000),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        Some(Money::from("2 USD")),
    ));

    execution_engine.process(&fill);
    let (event_count, filled_qty, trade_ids, position_count) = {
        let cache = execution_engine.cache().borrow();
        let order = cache.order(&client_order_id).unwrap();
        (
            order.event_count(),
            order.filled_qty(),
            order.trade_ids().len(),
            cache.positions_total_count(None, None, None, None, None),
        )
    };

    execution_engine.process(&fill);
    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();

    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(order.filled_qty(), filled_qty);
    assert_eq!(order.event_count(), event_count);
    assert_eq!(order.trade_ids().len(), trade_ids);
    assert_eq!(
        cache.positions_total_count(None, None, None, None, None),
        position_count
    );
}

#[rstest]
#[case::live(false)]
#[case::reconciliation_with_other_snapshot(true)]
fn test_fill_price_restatement_keeps_quantity_and_updates_averages(
    mut execution_engine: ExecutionEngine,
    #[case] reconciliation: bool,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();
    let portfolio_events = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));

    let handler = TypedIntoHandler::from({
        let portfolio_events = portfolio_events.clone();
        move |event: OrderEventAny| {
            portfolio_events.borrow_mut().push(event);
        }
    });

    msgbus::register_order_event_endpoint(MessagingSwitchboard::portfolio_update_order(), handler);

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let trade_id = TradeId::new("E-19700101-000000-001-001-1");
    let original_px = Price::from("12");
    let restated_px = Price::from("9.47");

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(2))
        .build();
    let client_order_id = order.client_order_id();
    let order_side = order.order_side();
    let order_type = order.order_type();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(
        &order,
        AccountId::test_default(),
    ));

    let fill = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        client_order_id,
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        trade_id,
        order.order_side(),
        order.order_type(),
        Quantity::from(2),
        original_px,
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        None,
    ));
    execution_engine.process(&fill);

    let snapshot = if reconciliation {
        let snapshot_order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(trader_id)
            .strategy_id(StrategyId::external())
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-SNAPSHOT-PRICE"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(1))
            .tags(vec![Ustr::from(RECONCILIATION_ORDER_TAG)])
            .build();
        execution_engine
            .cache()
            .borrow_mut()
            .add_order(
                snapshot_order.clone(),
                None,
                Some(ClientId::from("STUB")),
                true,
            )
            .unwrap();
        execution_engine.process(&TestOrderEventStubs::submitted(
            &snapshot_order,
            AccountId::test_default(),
        ));
        let mut snapshot_fill = build_order_filled(
            trader_id,
            StrategyId::external(),
            instrument.id(),
            snapshot_order.client_order_id(),
            VenueOrderId::from("V-SNAPSHOT-PRICE"),
            AccountId::test_default(),
            TradeId::from("T-SNAPSHOT-PRICE"),
            OrderSide::Buy,
            OrderType::Market,
            Quantity::from(1),
            Price::from("11.25"),
            instrument.quote_currency(),
            LiquiditySide::Taker,
            None,
            None,
        );
        snapshot_fill.ts_event = UnixNanos::from(2_000_000);
        snapshot_fill.reconciliation = true;
        execution_engine.process(&OrderEventAny::Filled(snapshot_fill));

        let cache = execution_engine.cache().borrow();
        let position_id = cache
            .position_id(&snapshot_order.client_order_id())
            .unwrap();
        Some((*cache.position(position_id).unwrap()).clone())
    } else {
        None
    };

    let restatement = OrderEventAny::Filled(
        OrderFilledSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(instrument.id())
            .client_order_id(client_order_id)
            .venue_order_id(VenueOrderId::from("V-001"))
            .account_id(AccountId::test_default())
            .trade_id(trade_id)
            .order_side(order.order_side())
            .order_type(order.order_type())
            .last_qty(Quantity::from(2))
            .last_px(restated_px)
            .currency(instrument.quote_currency())
            .liquidity_side(LiquiditySide::Maker)
            .event_id(UUID4::new())
            .ts_event(UnixNanos::from(1_000_000))
            .reconciliation(reconciliation)
            .build(),
    );
    execution_engine.process(&restatement);

    {
        let cache = execution_engine.cache().borrow();
        let order = cache.order(&client_order_id).unwrap();
        let position = cache.position(&order.position_id().unwrap()).unwrap();

        let stored_px = order.events().iter().find_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.last_px == original_px => Some(fill.last_px),
            _ => None,
        });

        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.filled_qty().as_decimal(), Decimal::from(2));
        assert!(order.leaves_qty().is_zero());
        assert_eq!(order.avg_px(), Some(dec!(9.47)));
        assert_eq!(stored_px, Some(original_px));
        assert_eq!(position.quantity.as_decimal(), Decimal::from(2));
        assert_eq!(position.avg_px_open, restated_px.as_decimal());
        let portfolio_fills = portfolio_events
            .borrow()
            .iter()
            .filter(|event| matches!(event, OrderEventAny::Filled(_)))
            .count();
        assert_eq!(portfolio_fills, 1 + usize::from(reconciliation));

        if let Some(snapshot) = &snapshot {
            let current = cache.position(&snapshot.id).unwrap();
            assert_eq!(
                serde_json::to_value(&*current).unwrap(),
                serde_json::to_value(snapshot).unwrap(),
            );
        }
    }

    execution_engine.process(&OrderEventAny::Filled(
        OrderFilledSpec::builder()
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument.id())
            .client_order_id(client_order_id)
            .venue_order_id(VenueOrderId::from("V-001"))
            .account_id(AccountId::test_default())
            .trade_id(trade_id)
            .order_side(order_side)
            .order_type(order_type)
            .last_qty(Quantity::from(2))
            .last_px(original_px)
            .currency(instrument.quote_currency())
            .liquidity_side(LiquiditySide::Maker)
            .event_id(UUID4::new())
            .ts_event(UnixNanos::from(1_000_000))
            .reconciliation(reconciliation)
            .build(),
    ));

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    let position = cache.position(&order.position_id().unwrap()).unwrap();
    assert_eq!(order.filled_qty().as_decimal(), Decimal::from(2));
    assert_eq!(order.avg_px(), Some(dec!(12)));
    assert_eq!(position.quantity.as_decimal(), Decimal::from(2));
    assert_eq!(position.avg_px_open, original_px.as_decimal());

    if let Some(snapshot) = &snapshot {
        let current = cache.position(&snapshot.id).unwrap();
        assert_eq!(
            serde_json::to_value(&*current).unwrap(),
            serde_json::to_value(snapshot).unwrap(),
        );
    }
}

#[rstest]
fn test_fill_price_restatement_does_not_flip_netting_position(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let buy_trade_id = TradeId::new("E-19700101-000000-001-001-1");
    let sell_trade_id = TradeId::new("E-19700101-000000-001-002-1");

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();

    let buy = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(2))
        .build();
    let sell = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-002-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(3))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(buy.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(sell.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(
        &buy,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::submitted(
        &sell,
        AccountId::test_default(),
    ));

    let buy_fill = OrderEventAny::Filled(build_order_filled(
        buy.trader_id(),
        buy.strategy_id(),
        instrument.id(),
        buy.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        buy_trade_id,
        OrderSide::Buy,
        buy.order_type(),
        Quantity::from(2),
        Price::from("12"),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        None,
    ));
    execution_engine.process(&buy_fill);

    let sell_fill = OrderEventAny::Filled(build_order_filled(
        sell.trader_id(),
        sell.strategy_id(),
        instrument.id(),
        sell.client_order_id(),
        VenueOrderId::from("V-002"),
        AccountId::test_default(),
        sell_trade_id,
        OrderSide::Sell,
        sell.order_type(),
        Quantity::from(3),
        Price::from("10"),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        None,
    ));
    execution_engine.process(&sell_fill);

    let position_id = {
        let cache = execution_engine.cache().borrow();
        let position_id = cache.order(&buy.client_order_id()).unwrap().position_id();
        let position = cache.position(&position_id.unwrap()).unwrap();
        assert_eq!(position.side, PositionSide::Short);
        assert_eq!(position.quantity.as_decimal(), Decimal::from(1));
        position.id
    };

    let restatement = OrderEventAny::Filled(
        OrderFilledSpec::builder()
            .trader_id(buy.trader_id())
            .strategy_id(buy.strategy_id())
            .instrument_id(instrument.id())
            .client_order_id(buy.client_order_id())
            .venue_order_id(VenueOrderId::from("V-001"))
            .account_id(AccountId::test_default())
            .trade_id(buy_trade_id)
            .order_side(OrderSide::Buy)
            .order_type(buy.order_type())
            .last_qty(Quantity::from(2))
            .last_px(Price::from("10.2"))
            .currency(instrument.quote_currency())
            .liquidity_side(LiquiditySide::Maker)
            .event_id(UUID4::new())
            .build(),
    );
    execution_engine.process(&restatement);

    let cache = execution_engine.cache().borrow();
    let position = cache.position(&position_id).unwrap();
    let buy_order = cache.order(&buy.client_order_id()).unwrap();

    assert_eq!(position.side, PositionSide::Short);
    assert_eq!(position.quantity.as_decimal(), Decimal::from(1));
    assert_eq!(position.avg_px_open, Price::from("10").as_decimal());
    assert_eq!(buy_order.filled_qty().as_decimal(), Decimal::from(2));
    assert_eq!(buy_order.avg_px(), Some(dec!(10.2)));
}

#[rstest]
fn test_handle_multiple_partial_fill_events(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order_submitted_event = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&order_submitted_event);

    let order_accepted_event = TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order_accepted_event);

    let expected_position_id = PositionId::from(format!("{}-{}", instrument.id, strategy_id));

    let position = Position::new(
        &instrument.clone().into(),
        build_order_filled(
            order.trader_id(),
            order.strategy_id(),
            instrument.id(),
            order.client_order_id(),
            VenueOrderId::from("V-001"),
            AccountId::test_default(),
            TradeId::new("E-19700101-000000-001-001-0"), // Different trade ID
            order.order_side(),
            order.order_type(),
            order.quantity(),
            Price::from_str("1.0").unwrap(),
            instrument.quote_currency(),
            LiquiditySide::Maker,
            Some(expected_position_id),
            Some(Money::from("2 USD")),
        ),
    );

    execution_engine
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    // First partial fill: 20,100
    let fill_event_1 = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("E-19700101-000000-001-001-1"),
        order.order_side(),
        order.order_type(),
        Quantity::from(20_100), // First partial fill
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None, // No position_id
        Some(Money::from("2 USD")),
    ));
    execution_engine.process(&fill_event_1);

    // Second partial fill: 19,900
    let fill_event_2 = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("E-19700101-000000-001-001-2"),
        order.order_side(),
        order.order_type(),
        Quantity::from(19_900), // Second partial fill
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None, // No position_id
        Some(Money::from("2 USD")),
    ));
    execution_engine.process(&fill_event_2);

    // Third partial fill: 60,000 (completes the order)
    let fill_event_3 = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::new("E-19700101-000000-001-001-3"),
        order.order_side(),
        order.order_type(),
        Quantity::from(60_000), // Third partial fill (completes 100,000)
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None, // No position_id
        Some(Money::from("2 USD")),
    ));
    execution_engine.process(&fill_event_3);
    let cache = execution_engine.cache().borrow();

    assert!(
        cache.position_exists(&expected_position_id),
        "Position should exist with generated ID"
    );

    assert!(
        cache.is_position_open(&expected_position_id),
        "Position should be open"
    );

    assert!(
        !cache.is_position_closed(&expected_position_id),
        "Position should not be closed"
    );

    let position = cache
        .position(&expected_position_id)
        .expect("Position should be retrievable");

    assert_eq!(
        position.id, expected_position_id,
        "Position should have correct ID"
    );

    assert!(
        cache
            .position_ids(None, None, None, None)
            .contains(&expected_position_id),
        "Position ID should be in position IDs list"
    );

    assert!(
        !cache
            .position_closed_ids(
                Some(&Venue::test_default()),
                Some(&instrument.id),
                Some(&strategy_id),
                None
            )
            .contains(&expected_position_id),
        "Position should not be in closed IDs for strategy"
    );

    assert!(
        !cache
            .position_closed_ids(None, None, None, None)
            .contains(&expected_position_id),
        "Position should not be in closed IDs"
    );

    assert!(
        cache
            .position_open_ids(
                Some(&Venue::test_default()),
                Some(&instrument.id),
                Some(&strategy_id),
                None
            )
            .contains(&expected_position_id),
        "Position should be in open IDs for strategy"
    );

    assert!(
        cache
            .position_open_ids(None, None, None, None)
            .contains(&expected_position_id),
        "Position should be in open IDs"
    );

    assert_eq!(
        cache.positions_total_count(None, None, None, None, None),
        1,
        "Total position count should be 1"
    );

    assert_eq!(
        cache.positions_open_count(None, None, None, None, None),
        1,
        "Open position count should be 1"
    );

    assert_eq!(
        cache.positions_closed_count(None, None, None, None, None),
        0,
        "Closed position count should be 0"
    );
}

#[rstest]
fn test_handle_position_opening_with_position_id_none(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order_submitted_event = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&order_submitted_event);

    let order_accepted_event = TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order_accepted_event);

    let order_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &order),
        &instrument.clone().into(),
        Some(TradeId::new("E-19700101-000000-001-001")),
        None,                            // position_id = None (let engine generate it)
        None,                            // last_px
        None,                            // last_qty
        None,                            // liquidity_side
        None,                            // commission
        None,                            // ts_filled_ns
        Some(AccountId::test_default()), // account_id
    );

    execution_engine.process(&order_filled_event);
    let cache = execution_engine.cache().borrow();
    let position_ids = cache.position_ids(None, None, None, None);
    assert_eq!(position_ids.len(), 1, "Should have exactly one position");

    // Get the generated position ID
    let generated_position_id = position_ids
        .iter()
        .next()
        .expect("Should have one position ID");

    let position = cache
        .position(generated_position_id)
        .expect("Position should exist");

    assert!(position.is_open(), "Position should be open");

    assert!(!position.is_closed(), "Position should not be closed");

    assert_eq!(
        position.strategy_id, strategy_id,
        "Position should have correct strategy ID"
    );

    assert_eq!(
        position.instrument_id, instrument.id,
        "Position should have correct instrument ID"
    );

    assert!(
        cache.position_exists(generated_position_id),
        "Position should exist with generated ID"
    );

    assert!(
        cache.is_position_open(generated_position_id),
        "Position should be open"
    );

    assert!(
        !cache.is_position_closed(generated_position_id),
        "Position should not be closed"
    );

    assert!(
        cache
            .position_ids(None, None, None, None)
            .contains(generated_position_id),
        "Position ID should be in position IDs list"
    );

    assert!(
        cache
            .position_open_ids(None, None, None, None)
            .contains(generated_position_id),
        "Position should be in open IDs"
    );

    assert!(
        !cache
            .position_closed_ids(None, None, None, None)
            .contains(generated_position_id),
        "Position should not be in closed IDs"
    );

    assert_eq!(
        cache.positions_total_count(None, None, None, None, None),
        1,
        "Total position count should be 1"
    );

    assert_eq!(
        cache.positions_open_count(None, None, None, None, None),
        1,
        "Open position count should be 1"
    );

    assert_eq!(
        cache.positions_closed_count(None, None, None, None, None),
        0,
        "Closed position count should be 0"
    );
}

#[rstest]
fn test_add_to_existing_position_on_order_fill(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let order1 = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-ADD-1"))
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order1.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order1_submitted_event = TestOrderEventStubs::submitted(&order1, AccountId::test_default());
    execution_engine.process(&order1_submitted_event);

    let order1_accepted_event = TestOrderEventStubs::accepted(
        &order1,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order1_accepted_event);

    // Fill first order to create a position
    let order1_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &order1),
        &instrument.clone().into(),
        Some(TradeId::new("E-19700101-000000-001-001-1")),
        None,                            // Let system generate position ID
        None,                            // last_px
        None,                            // last_qty
        None,                            // liquidity_side
        None,                            // commission
        None,                            // ts_filled_ns
        Some(AccountId::test_default()), // account_id
    );
    execution_engine.process(&order1_filled_event);

    // Get the created position ID
    let cache = execution_engine.cache().borrow();
    let position_ids = cache.position_ids(None, None, None, None);

    assert_eq!(
        position_ids.len(),
        1,
        "Should have exactly one position after first fill"
    );
    let expected_position_id = *position_ids.iter().next().unwrap();
    println!("Expected position ID: {expected_position_id:?}");
    drop(cache);

    let order2 = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-ADD-2"))
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order2.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order2_submitted_event = TestOrderEventStubs::submitted(&order2, AccountId::test_default());
    execution_engine.process(&order2_submitted_event);

    let order2_accepted_event = TestOrderEventStubs::accepted(
        &order2,
        AccountId::test_default(),
        VenueOrderId::from("V-002"),
    );
    execution_engine.process(&order2_accepted_event);

    let order2_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &order2),
        &instrument.clone().into(),
        Some(TradeId::new("E-19700101-000000-001-001-2")),
        Some(expected_position_id),      // Specify existing position ID
        None,                            // last_px
        None,                            // last_qty
        None,                            // liquidity_side
        None,                            // commission
        None,                            // ts_filled_ns
        Some(AccountId::test_default()), // account_id
    );
    execution_engine.process(&order2_filled_event);
    let cache = execution_engine.cache().borrow();

    assert!(
        cache.position_exists(&expected_position_id),
        "Position should exist after second fill"
    );

    assert!(
        cache.is_position_open(&expected_position_id),
        "Position should be open after second fill"
    );

    assert!(
        !cache.is_position_closed(&expected_position_id),
        "Position should not be closed after second fill"
    );

    let position = cache
        .position(&expected_position_id)
        .expect("Position should be retrievable");

    assert_eq!(
        position.buy_qty,
        Quantity::from(200_000), // 100_000 + 100_000
        "Position should have combined quantity from both orders"
    );

    assert_eq!(
        position.id, expected_position_id,
        "Position should have the expected ID"
    );

    assert_eq!(
        position.strategy_id, strategy_id,
        "Position should have correct strategy ID"
    );

    assert_eq!(
        position.instrument_id, instrument.id,
        "Position should have correct instrument ID"
    );

    assert_eq!(
        cache.positions_total_count(None, None, None, None, None),
        1,
        "Total position count should be 1"
    );

    assert_eq!(
        cache.positions_open_count(None, None, None, None, None),
        1,
        "Open position count should be 1"
    );

    assert_eq!(
        cache.positions_closed_count(None, None, None, None, None),
        0,
        "Closed position count should be 0"
    );

    assert!(
        cache
            .position_open_ids(None, None, None, None)
            .contains(&expected_position_id),
        "Position should be in open IDs"
    );

    assert!(
        !cache
            .position_closed_ids(None, None, None, None)
            .contains(&expected_position_id),
        "Position should not be in closed IDs"
    );

    assert_eq!(
        cache
            .position_open_ids(
                Some(&Venue::test_default()),
                Some(&instrument.id),
                Some(&strategy_id),
                None
            )
            .len(),
        1,
        "Should have 1 open position for strategy"
    );

    assert_eq!(
        cache
            .position_closed_ids(
                Some(&Venue::test_default()),
                Some(&instrument.id),
                Some(&strategy_id),
                None
            )
            .len(),
        0,
        "Should have 0 closed positions for strategy"
    );
}

#[rstest]
fn test_close_position_on_order_fill(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let order1 = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-CLOSE-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from_str("1.00000").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order1.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order1_submitted_event = TestOrderEventStubs::submitted(&order1, AccountId::test_default());
    execution_engine.process(&order1_submitted_event);

    let order1_accepted_event = TestOrderEventStubs::accepted(
        &order1,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order1_accepted_event);

    // For netting OMS, position ID is determined as {instrument_id}-{strategy_id}
    let position_id = PositionId::new(format!("{}-{}", instrument.id, strategy_id));

    // Fill first order to open position
    let order1_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &order1),
        &instrument.clone().into(),
        Some(TradeId::new("E-19700101-000000-001-001-1")),
        None,
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    execution_engine.process(&order1_filled_event);

    {
        let cache = execution_engine.cache().borrow();
        assert!(
            cache.position_exists(&position_id),
            "Position should exist after first fill"
        );
        assert!(
            cache.is_position_open(&position_id),
            "Position should be open after first fill"
        );
        assert!(
            !cache.is_position_closed(&position_id),
            "Position should not be closed after first fill"
        );
    } // Cache borrow ends here

    let order2 = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-CLOSE-2"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from_str("1.00000").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order2.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order2_submitted_event = TestOrderEventStubs::submitted(&order2, AccountId::test_default());
    execution_engine.process(&order2_submitted_event);

    let order2_accepted_event = TestOrderEventStubs::accepted(
        &order2,
        AccountId::test_default(),
        VenueOrderId::from("V-002"),
    );
    execution_engine.process(&order2_accepted_event);

    let order2_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &order2),
        &instrument.into(),
        Some(TradeId::new("E-19700101-000000-001-001-2")),
        None,
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    execution_engine.process(&order2_filled_event);

    {
        let cache = execution_engine.cache().borrow();

        assert!(
            cache.position_exists(&position_id),
            "Position should still exist after closing"
        );

        let position = cache.position(&position_id).expect("Position should exist");
        assert!(
            position.is_closed(),
            "Position should be closed after second fill"
        );

        assert!(
            !position.is_open(),
            "Position should not be open after second fill"
        );

        assert!(
            cache.is_position_closed(&position_id),
            "Cache should report position as closed"
        );

        assert!(
            !cache.is_position_open(&position_id),
            "Cache should not report position as open"
        );

        assert_eq!(
            cache.positions_total_count(None, None, None, None, None),
            1,
            "Total position count should be 1"
        );

        assert_eq!(
            cache.positions_open_count(None, None, None, None, None),
            0,
            "Open position count should be 0"
        );

        assert_eq!(
            cache.positions_closed_count(None, None, None, None, None),
            1,
            "Closed position count should be 1"
        );

        assert!(
            !cache
                .position_open_ids(None, None, None, None)
                .contains(&position_id),
            "Position should not be in open IDs"
        );

        assert!(
            cache
                .position_closed_ids(None, None, None, None)
                .contains(&position_id),
            "Position should be in closed IDs"
        );
    } // Cache borrow ends here
}

#[rstest]
fn test_multiple_strategy_positions_opened(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy1_id = StrategyId::from("TEST-STRATEGY-001");
    let strategy2_id = StrategyId::from("TEST-STRATEGY-002");
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let order1 = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(trader_id)
        .strategy_id(strategy1_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from_str("1.00000").unwrap())
        .build();

    let order2 = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(trader_id)
        .strategy_id(strategy2_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-002-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from_str("1.00000").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order1.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order2.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    // For netting OMS, position IDs are determined as {instrument_id}-{strategy_id}
    let position1_id = PositionId::new(format!("{}-{}", instrument.id, strategy1_id));
    let position2_id = PositionId::new(format!("{}-{}", instrument.id, strategy2_id));

    let order1_submitted_event = TestOrderEventStubs::submitted(&order1, AccountId::test_default());
    execution_engine.process(&order1_submitted_event);

    let order1_accepted_event = TestOrderEventStubs::accepted(
        &order1,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order1_accepted_event);

    let order1_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &order1),
        &instrument.clone().into(),
        Some(TradeId::new("E-19700101-000000-001-001-1")),
        None,
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    execution_engine.process(&order1_filled_event);

    let order2_submitted_event = TestOrderEventStubs::submitted(&order2, AccountId::test_default());
    execution_engine.process(&order2_submitted_event);

    let order2_accepted_event = TestOrderEventStubs::accepted(
        &order2,
        AccountId::test_default(),
        VenueOrderId::from("V-002"),
    );
    execution_engine.process(&order2_accepted_event);

    let order2_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &order2),
        &instrument.clone().into(),
        Some(TradeId::new("E-19700101-000000-001-001-2")),
        None,
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    execution_engine.process(&order2_filled_event);

    let cache = execution_engine.cache().borrow();

    assert!(
        cache.position_exists(&position1_id),
        "Position 1 should exist"
    );
    assert!(
        cache.position_exists(&position2_id),
        "Position 2 should exist"
    );

    assert!(
        cache.is_position_open(&position1_id),
        "Position 1 should be open"
    );
    assert!(
        cache.is_position_open(&position2_id),
        "Position 2 should be open"
    );

    assert!(
        !cache.is_position_closed(&position1_id),
        "Position 1 should not be closed"
    );
    assert!(
        !cache.is_position_closed(&position2_id),
        "Position 2 should not be closed"
    );

    assert!(
        cache.position(&position1_id).is_some(),
        "Position 1 should be retrievable"
    );
    assert!(
        cache.position(&position2_id).is_some(),
        "Position 2 should be retrievable"
    );

    let venue = Venue::test_default();
    assert!(
        cache
            .position_ids(
                Some(&venue),
                Some(&instrument.id),
                Some(&strategy1_id),
                None
            )
            .contains(&position1_id),
        "Position 1 should be in strategy1's position IDs"
    );
    assert!(
        cache
            .position_ids(
                Some(&venue),
                Some(&instrument.id),
                Some(&strategy2_id),
                None
            )
            .contains(&position2_id),
        "Position 2 should be in strategy2's position IDs"
    );

    assert!(
        cache
            .position_ids(None, None, None, None)
            .contains(&position1_id),
        "Position 1 should be in global position IDs"
    );
    assert!(
        cache
            .position_ids(None, None, None, None)
            .contains(&position2_id),
        "Position 2 should be in global position IDs"
    );

    assert_eq!(
        cache.position_open_ids(None, None, None, None).len(),
        2,
        "Should have 2 open positions globally"
    );

    assert_eq!(
        cache
            .position_open_ids(
                Some(&venue),
                Some(&instrument.id),
                Some(&strategy1_id),
                None
            )
            .len(),
        1,
        "Strategy1 should have 1 open position"
    );

    assert_eq!(
        cache
            .position_open_ids(
                Some(&venue),
                Some(&instrument.id),
                Some(&strategy2_id),
                None
            )
            .len(),
        1,
        "Strategy2 should have 1 open position"
    );

    assert!(
        cache
            .position_open_ids(
                Some(&venue),
                Some(&instrument.id),
                Some(&strategy1_id),
                None
            )
            .contains(&position1_id),
        "Position 1 should be in strategy1's open IDs"
    );
    assert!(
        cache
            .position_open_ids(
                Some(&venue),
                Some(&instrument.id),
                Some(&strategy2_id),
                None
            )
            .contains(&position2_id),
        "Position 2 should be in strategy2's open IDs"
    );
    assert!(
        cache
            .position_open_ids(None, None, None, None)
            .contains(&position1_id),
        "Position 1 should be in global open IDs"
    );
    assert!(
        cache
            .position_open_ids(None, None, None, None)
            .contains(&position2_id),
        "Position 2 should be in global open IDs"
    );

    assert!(
        !cache
            .position_closed_ids(
                Some(&venue),
                Some(&instrument.id),
                Some(&strategy1_id),
                None
            )
            .contains(&position1_id),
        "Position 1 should not be in strategy1's closed IDs"
    );
    assert!(
        !cache
            .position_closed_ids(
                Some(&venue),
                Some(&instrument.id),
                Some(&strategy2_id),
                None
            )
            .contains(&position2_id),
        "Position 2 should not be in strategy2's closed IDs"
    );
    assert!(
        !cache
            .position_closed_ids(None, None, None, None)
            .contains(&position1_id),
        "Position 1 should not be in global closed IDs"
    );
    assert!(
        !cache
            .position_closed_ids(None, None, None, None)
            .contains(&position2_id),
        "Position 2 should not be in global closed IDs"
    );

    assert_eq!(
        cache.positions_total_count(None, None, None, None, None),
        2,
        "Total position count should be 2"
    );

    assert_eq!(
        cache.positions_open_count(None, None, None, None, None),
        2,
        "Open position count should be 2"
    );

    assert_eq!(
        cache.positions_closed_count(None, None, None, None, None),
        0,
        "Closed position count should be 0"
    );
}

// test_multiple_strategy_positions_one_active_one_closed

#[rstest]
fn test_flip_position_on_opposite_filled_same_position_sell(mut execution_engine: ExecutionEngine) {
    assert_flip_position_on_opposite_filled_same_position(
        &mut execution_engine,
        OrderSide::Buy,
        OrderSide::Sell,
        PositionSide::Long,
        PositionSide::Short,
        "P-19700101-000000-000-000-1",
        "3 USD",
        "2 USD",
        "1 USD",
    );
}

#[rstest]
fn test_flip_position_on_opposite_filled_same_position_buy(mut execution_engine: ExecutionEngine) {
    assert_flip_position_on_opposite_filled_same_position(
        &mut execution_engine,
        OrderSide::Sell,
        OrderSide::Buy,
        PositionSide::Short,
        PositionSide::Long,
        "P-19700101-000000-000-None-1",
        "2 USD",
        "1.333333333 USD",
        "0.666666667 USD",
    );
}

#[expect(clippy::too_many_arguments)]
fn assert_flip_position_on_opposite_filled_same_position(
    execution_engine: &mut ExecutionEngine,
    opening_side: OrderSide,
    reversing_side: OrderSide,
    initial_position_side: PositionSide,
    flipped_position_side: PositionSide,
    position_id: &str,
    reversing_commission: &str,
    closing_commission: &str,
    opening_commission: &str,
) {
    let closing_commission = match (FIXED_PRECISION, closing_commission) {
        (16, "1.333333333 USD") => "1.3333333333333333 USD",
        (_, value) => value,
    };

    let opening_commission = match (FIXED_PRECISION, opening_commission) {
        (16, "0.666666667 USD") => "0.6666666666666667 USD",
        (_, value) => value,
    };

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Hedging,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();

    let order1 = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(opening_side)
        .quantity(Quantity::from(100_000))
        .build();
    let order2 = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-002-1"))
        .side(reversing_side)
        .quantity(Quantity::from(150_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order1.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order2.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let position_id = PositionId::from(position_id);
    execution_engine.process(&TestOrderEventStubs::submitted(
        &order1,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order1,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    ));
    let order1_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(execution_engine, &order1),
        &instrument.clone().into(),
        Some(TradeId::new("E-19700101-000000-001-001-1")),
        Some(position_id),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    execution_engine.process(&order1_filled_event);

    {
        let cache = execution_engine.cache().borrow();
        assert!(cache.position_exists(&position_id));
        assert!(cache.is_position_open(&position_id));
        let position = cache.position(&position_id).expect("Position should exist");
        assert_eq!(position.side, initial_position_side);
        assert_eq!(position.quantity, Quantity::from(100_000));
    }

    execution_engine.process(&TestOrderEventStubs::submitted(
        &order2,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order2,
        AccountId::test_default(),
        VenueOrderId::from("V-002"),
    ));
    let order2_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(execution_engine, &order2),
        &instrument.clone().into(),
        Some(TradeId::new("E-19700101-000000-001-001-2")),
        Some(position_id),
        None,
        None,
        None,
        Some(Money::from(reversing_commission)),
        None,
        Some(AccountId::test_default()),
    );

    let OrderEventAny::Filled(flip_fill) = &order2_filled_event else {
        unreachable!("test fill fixture should produce an OrderFilled event")
    };

    let flip_fill_event_id = flip_fill.event_id;
    execution_engine.process(&order2_filled_event);

    let cache = execution_engine.cache().borrow();
    assert_eq!(cache.positions_open_count(None, None, None, None, None), 1);
    assert_eq!(
        cache.positions_closed_count(None, None, None, None, None),
        1
    );
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 2);

    let original_position = cache
        .position(&position_id)
        .expect("Original position should exist");
    assert!(original_position.is_closed());
    let close_split = original_position
        .events
        .last()
        .expect("closed position should include the closing split fill");
    assert_eq!(close_split.event_id, flip_fill_event_id);
    assert_eq!(
        close_split.commission,
        Some(Money::from_str_exact(closing_commission).unwrap()),
    );

    let open_position_ids = cache.position_open_ids(None, None, None, None);
    assert_eq!(open_position_ids.len(), 1);
    let flipped_position_id = open_position_ids.iter().next().unwrap();
    let flipped_position = cache
        .position(flipped_position_id)
        .expect("Flipped position should exist");
    assert_eq!(flipped_position.side, flipped_position_side);
    assert_eq!(flipped_position.quantity, Quantity::from(50_000));
    assert_eq!(
        flipped_position
            .events
            .first()
            .expect("flipped position should include the opening split fill")
            .commission,
        Some(Money::from_str_exact(opening_commission).unwrap()),
    );
    assert_eq!(flipped_position.strategy_id, strategy_id);
    assert_eq!(flipped_position.instrument_id, instrument.id);
}

#[rstest]
fn test_flip_position_on_flat_position_then_filled_reusing_position_id(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Hedging,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let order1 = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .build();

    let order2 = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-002-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let order3 = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-003-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order1.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order2.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order3.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let position_id = PositionId::from("P-19700101-000000-000-001-1");

    let order1_submitted_event = TestOrderEventStubs::submitted(&order1, AccountId::test_default());
    execution_engine.process(&order1_submitted_event);

    let order1_accepted_event = TestOrderEventStubs::accepted(
        &order1,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order1_accepted_event);

    let order1_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &order1),
        &instrument.clone().into(),
        Some(TradeId::new("E-19700101-000000-001-001-1")),
        Some(position_id),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    execution_engine.process(&order1_filled_event);

    {
        let cache = execution_engine.cache().borrow();
        assert!(
            cache.position_exists(&position_id),
            "Initial position should exist"
        );
        assert!(
            cache.is_position_open(&position_id),
            "Initial position should be open"
        );

        let position = cache.position(&position_id).expect("Position should exist");
        assert_eq!(
            position.side,
            PositionSide::Short,
            "Position should be short"
        );
        assert_eq!(
            position.quantity,
            Quantity::from(100_000),
            "Position quantity should be 100,000"
        );
    }

    let order2_submitted_event = TestOrderEventStubs::submitted(&order2, AccountId::test_default());
    execution_engine.process(&order2_submitted_event);

    let order2_accepted_event = TestOrderEventStubs::accepted(
        &order2,
        AccountId::test_default(),
        VenueOrderId::from("V-002"),
    );
    execution_engine.process(&order2_accepted_event);

    let order2_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &order2),
        &instrument.into(),
        Some(TradeId::new("E-19700101-000000-001-001-2")),
        Some(position_id), // Fill against the same position
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    execution_engine.process(&order2_filled_event);

    {
        let cache = execution_engine.cache().borrow();
        let position = cache.position(&position_id).expect("Position should exist");
        assert!(position.is_closed(), "Position should be closed (flat)");
        assert_eq!(
            position.signed_qty,
            Decimal::ZERO,
            "Position signed quantity should be 0"
        );
    }

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            order3.clone(),
            Some(position_id),
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();

    // because it's trying to use a closed position ID
    {
        let cache = execution_engine.cache().borrow();
        let cached_order3 = cache
            .order(&order3.client_order_id())
            .expect("Order 3 should be in cache");

        assert_eq!(
            cached_order3.status(),
            OrderStatus::Initialized,
            "Order 3 should remain initialized when using closed position ID"
        );
    }
}

#[rstest]
fn test_cached_position_id_used_for_netting_fill(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    // Add order WITH a user-supplied position_id in the cache
    let user_position_id = PositionId::from("MY-CUSTOM-POS-1");
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            order.clone(),
            Some(user_position_id),
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();

    let order_submitted_event = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&order_submitted_event);

    let order_accepted_event = TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order_accepted_event);

    let netting_position_id = PositionId::new(format!("{}-{}", instrument.id, strategy_id));

    // Fill with position_id = None; engine should use cached value
    let order_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &order),
        &instrument.into(),
        Some(TradeId::new("E-19700101-000000-001-001-1")),
        None,
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    execution_engine.process(&order_filled_event);

    let cache = execution_engine.cache().borrow();

    // The cached user-supplied position_id must be used, NOT the netting-generated one
    assert!(
        cache.position_exists(&user_position_id),
        "Position should exist with user-supplied ID"
    );
    assert!(
        cache.is_position_open(&user_position_id),
        "Position should be open"
    );

    assert!(
        !cache.position_exists(&netting_position_id),
        "No position should exist with the netting-generated ID"
    );

    assert_eq!(
        cache.positions_total_count(None, None, None, None, None),
        1,
        "Total position count should be 1"
    );
}

#[rstest]
fn test_cached_position_id_used_for_hedging_fill(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Hedging,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    // Add order WITH a user-supplied position_id in the cache
    let user_position_id = PositionId::from("MY-HEDGE-POS-1");
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            order.clone(),
            Some(user_position_id),
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();

    let order_submitted_event = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&order_submitted_event);

    let order_accepted_event = TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order_accepted_event);

    // Fill with position_id = None; engine should use cached value
    let cached_order = cached_order_or(&execution_engine, &order);
    let instrument_any: InstrumentAny = instrument.into();
    let mut fill_builder = OrderFilledTestBuilder::new(&cached_order, &instrument_any);
    fill_builder
        .trade_id(TradeId::new("E-19700101-000000-001-001-1"))
        .without_position_id()
        .account_id(AccountId::test_default());

    let order_filled_event = fill_builder.build();
    execution_engine.process(&order_filled_event);

    let cache = execution_engine.cache().borrow();

    assert!(
        cache.position_exists(&user_position_id),
        "Position should exist with user-supplied ID"
    );
    assert!(
        cache.is_position_open(&user_position_id),
        "Position should be open"
    );

    let position = cache
        .position(&user_position_id)
        .expect("Position should exist");
    assert_eq!(position.side, PositionSide::Long, "Position should be long");
    assert_eq!(
        position.quantity,
        Quantity::from(100_000),
        "Position quantity should be 100,000"
    );
}

#[rstest]
fn test_conflicting_venue_position_id_rejects_hedging_fill(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Hedging,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    // Cache order with user-supplied position_id
    let cached_position_id = PositionId::from("CACHED-POS");
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            order.clone(),
            Some(cached_position_id),
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();

    let order_submitted_event = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&order_submitted_event);

    let order_accepted_event = TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order_accepted_event);

    let venue_position_id = PositionId::from("VENUE-POS");
    let order_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &order),
        &instrument.into(),
        Some(TradeId::new("E-19700101-000000-001-001-1")),
        Some(venue_position_id),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );

    execution_engine.process(&order_filled_event);

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&order.client_order_id()).unwrap();

    assert_eq!(cached_order.status(), OrderStatus::Accepted);
    assert_eq!(cached_order.filled_qty(), Quantity::from(0));
    assert!(!cache.position_exists(&cached_position_id));
    assert!(!cache.position_exists(&venue_position_id));
}

#[rstest]
#[case(false)]
#[case(true)]
fn test_exec_algorithm_position_id_propagates_to_primary_order(
    mut execution_engine: ExecutionEngine,
    #[case] use_venue_position_id: bool,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Hedging,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let exec_algo_id = ExecAlgorithmId::new("TWAP");
    let primary_client_order_id = ClientOrderId::from("O-PRIMARY-001");
    let child_client_order_id = ClientOrderId::from("O-CHILD-001");

    // Primary order (the exec spawn parent)
    let primary_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(primary_client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(200_000))
        .exec_algorithm_id(exec_algo_id)
        .exec_spawn_id(primary_client_order_id)
        .build();

    // Child order (spawned by the exec algorithm, references primary via exec_spawn_id)
    let child_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(child_client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .exec_algorithm_id(exec_algo_id)
        .exec_spawn_id(primary_client_order_id)
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(primary_order, None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            child_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();

    let child_submitted_event =
        TestOrderEventStubs::submitted(&child_order, AccountId::test_default());
    execution_engine.process(&child_submitted_event);

    let child_accepted_event = TestOrderEventStubs::accepted(
        &child_order,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&child_accepted_event);

    let cached_child_order = cached_order_or(&execution_engine, &child_order);
    let instrument_any: InstrumentAny = instrument.into();
    let venue_position_id = PositionId::from("VENUE-POS");
    let mut fill_builder = OrderFilledTestBuilder::new(&cached_child_order, &instrument_any);
    fill_builder
        .trade_id(TradeId::new("E-19700101-000000-001-001-1"))
        .account_id(AccountId::test_default());

    if use_venue_position_id {
        fill_builder.position_id(venue_position_id);
    } else {
        fill_builder.without_position_id();
    }

    let child_filled_event = fill_builder.build();
    execution_engine.process(&child_filled_event);

    let cache = execution_engine.cache().borrow();

    let primary = cache
        .order(&primary_client_order_id)
        .expect("Primary order should be in cache");
    let position_id = primary
        .position_id()
        .expect("Primary order should have position_id assigned");
    let cached_position_id = cache
        .position_id(&primary_client_order_id)
        .copied()
        .expect("Cache should index position_id for primary order");

    assert_eq!(
        position_id, cached_position_id,
        "Primary order position_id and cache index should match"
    );

    if use_venue_position_id {
        assert_eq!(position_id, venue_position_id);
    }

    assert!(
        cache.position_exists(&position_id),
        "Position should exist with propagated ID"
    );
    assert!(
        cache.is_position_open(&position_id),
        "Position should be open"
    );
}

#[rstest]
fn test_exec_algorithm_rejected_foreign_fill_does_not_route_spawn(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = gbpusd_sim();
    let mut foreign_position = stub_position_long(audusd_sim());
    foreign_position.id = PositionId::from("P-FOREIGN-INSTRUMENT");

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Hedging,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.add_instrument(instrument.clone().into()).unwrap();
        cache.add_instrument(audusd_sim().into()).unwrap();
        cache.add_account(CashAccount::default().into()).unwrap();
        cache
            .add_position(&foreign_position, OmsType::Hedging)
            .unwrap();
    }

    let exec_algo_id = ExecAlgorithmId::new("TWAP");
    let primary_client_order_id = ClientOrderId::from("O-PRIMARY-FOREIGN");
    let child_client_order_id = ClientOrderId::from("O-CHILD-FOREIGN");
    let primary_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(primary_client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(200_000))
        .exec_algorithm_id(exec_algo_id)
        .exec_spawn_id(primary_client_order_id)
        .build();
    let child_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(child_client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .exec_algorithm_id(exec_algo_id)
        .exec_spawn_id(primary_client_order_id)
        .build();

    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache
            .add_order(primary_order, None, Some(ClientId::from("STUB")), true)
            .unwrap();
        cache
            .add_order(
                child_order.clone(),
                None,
                Some(ClientId::from("STUB")),
                true,
            )
            .unwrap();
    }

    execution_engine.process(&TestOrderEventStubs::submitted(
        &child_order,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &child_order,
        AccountId::test_default(),
        VenueOrderId::from("V-FOREIGN-001"),
    ));

    let cached_child = cached_order_or(&execution_engine, &child_order);
    let foreign_fill = TestOrderEventStubs::filled(
        &cached_child,
        &instrument.clone().into(),
        Some(TradeId::new("E-19700101-000000-001-001-8")),
        Some(foreign_position.id),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    execution_engine.process(&foreign_fill);

    {
        let cache = execution_engine.cache().borrow();
        let primary = cache.order(&primary_client_order_id).unwrap();
        assert_eq!(primary.position_id(), None);
        assert_eq!(cache.position_id(&primary_client_order_id), None);
        assert_eq!(
            cache.order(&child_client_order_id).unwrap().status(),
            OrderStatus::Accepted
        );
        let foreign = cache.position(&foreign_position.id).unwrap();
        assert!(
            !foreign
                .trade_ids
                .contains(&TradeId::new("E-19700101-000000-001-001-8"))
        );
    }

    let valid_fill = TestOrderEventStubs::filled(
        &cached_child,
        &instrument.clone().into(),
        Some(TradeId::new("E-19700101-000000-001-001-2")),
        None,
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    execution_engine.process(&valid_fill);

    let cache = execution_engine.cache().borrow();
    let primary = cache.order(&primary_client_order_id).unwrap();
    let position_id = primary
        .position_id()
        .expect("valid fill should route the execution spawn");
    assert_eq!(
        cache.position_id(&primary_client_order_id),
        Some(&position_id)
    );
    assert_eq!(
        cache.order(&child_client_order_id).unwrap().status(),
        OrderStatus::Filled
    );
    assert_eq!(
        cache.position(&position_id).unwrap().instrument_id,
        instrument.id
    );
}

#[rstest]
fn test_exec_algorithm_does_not_overwrite_primary_cached_position_id(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Hedging,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let exec_algo_id = ExecAlgorithmId::new("TWAP");
    let primary_client_order_id = ClientOrderId::from("O-PRIMARY-002");
    let child_client_order_id = ClientOrderId::from("O-CHILD-002");
    let user_position_id = PositionId::from("USER-ALGO-POS");

    let primary_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(primary_client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(200_000))
        .exec_algorithm_id(exec_algo_id)
        .exec_spawn_id(primary_client_order_id)
        .build();

    let child_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(child_client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .exec_algorithm_id(exec_algo_id)
        .exec_spawn_id(primary_client_order_id)
        .build();

    // Primary order submitted WITH a user-supplied position_id
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            primary_order,
            Some(user_position_id),
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            child_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();

    let child_submitted_event =
        TestOrderEventStubs::submitted(&child_order, AccountId::test_default());
    execution_engine.process(&child_submitted_event);

    let child_accepted_event = TestOrderEventStubs::accepted(
        &child_order,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&child_accepted_event);

    let child_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &child_order),
        &instrument.into(),
        Some(TradeId::new("E-19700101-000000-001-001-1")),
        None,
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    execution_engine.process(&child_filled_event);

    let cache = execution_engine.cache().borrow();

    // The primary order's cached position_id must NOT be overwritten
    let primary_cached_pos_id = cache
        .position_id(&primary_client_order_id)
        .expect("Primary should have cached position_id");
    assert_eq!(
        *primary_cached_pos_id, user_position_id,
        "Primary order's cached position_id should remain the user-supplied value"
    );
}

#[rstest]
fn test_flip_position_when_netting_oms(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let order1 = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .build();

    let order2 = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-002-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(200_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order1.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order2.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    // For netting OMS, position ID is determined as {instrument_id}-{strategy_id}
    let position_id = PositionId::new(format!("{}-{}", instrument.id, strategy_id));

    let order1_submitted_event = TestOrderEventStubs::submitted(&order1, AccountId::test_default());
    execution_engine.process(&order1_submitted_event);

    let order1_accepted_event = TestOrderEventStubs::accepted(
        &order1,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    execution_engine.process(&order1_accepted_event);

    let order1_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &order1),
        &instrument.clone().into(),
        Some(TradeId::new("E-19700101-000000-001-001-1")),
        None,
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    execution_engine.process(&order1_filled_event);

    {
        let cache = execution_engine.cache().borrow();
        assert!(
            cache.position_exists(&position_id),
            "Initial position should exist"
        );
        assert!(
            cache.is_position_open(&position_id),
            "Initial position should be open"
        );

        let position = cache.position(&position_id).expect("Position should exist");
        assert_eq!(
            position.side,
            PositionSide::Short,
            "Position should be short"
        );
        assert_eq!(
            position.quantity,
            Quantity::from(100_000),
            "Position quantity should be 100,000"
        );
    }

    let order2_submitted_event = TestOrderEventStubs::submitted(&order2, AccountId::test_default());
    execution_engine.process(&order2_submitted_event);

    let order2_accepted_event = TestOrderEventStubs::accepted(
        &order2,
        AccountId::test_default(),
        VenueOrderId::from("V-002"),
    );
    execution_engine.process(&order2_accepted_event);

    let order2_filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &order2),
        &instrument.into(),
        Some(TradeId::new("E-19700101-000000-001-001-2")),
        None,
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    execution_engine.process(&order2_filled_event);

    let cache = execution_engine.cache().borrow();

    let position = cache
        .position(&position_id)
        .expect("flipped position should exist");
    assert_eq!(
        position.id, position_id,
        "flipped position should have correct ID"
    );
    assert_eq!(
        position.quantity,
        Quantity::from(100_000),
        "flipped position should have quantity 100,000 after flip"
    );
    assert_eq!(
        position.side,
        PositionSide::Long,
        "flipped position should be long"
    );
}

#[rstest]
fn test_reduce_only_netting_fill_does_not_reduce_another_strategy_position(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let account_id = AccountId::test_default();
    let strategy_id = StrategyId::test_default();
    let other_strategy_id = StrategyId::from("OTHER-002");
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let other_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(other_strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-999-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let other_position_id = PositionId::new("P-OTHER");
    let other_fill = build_order_filled(
        other_order.trader_id(),
        other_order.strategy_id(),
        instrument.id(),
        other_order.client_order_id(),
        VenueOrderId::from("V-OTHER"),
        account_id,
        TradeId::new("E-19700101-000000-001-999-1"),
        other_order.order_side(),
        other_order.order_type(),
        other_order.quantity(),
        Price::from_str("1.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        Some(other_position_id),
        Some(Money::from("2 USD")),
    );
    let other_position = Position::new(&instrument.clone().into(), other_fill);

    execution_engine
        .cache()
        .borrow_mut()
        .add_position(&other_position, OmsType::Netting)
        .unwrap();

    let reduce_only_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-998-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .reduce_only(true)
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            reduce_only_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();

    let submitted_event = TestOrderEventStubs::submitted(&reduce_only_order, account_id);
    execution_engine.process(&submitted_event);

    let accepted_event =
        TestOrderEventStubs::accepted(&reduce_only_order, account_id, VenueOrderId::from("V-001"));
    execution_engine.process(&accepted_event);

    let filled_event = TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &reduce_only_order),
        &instrument.clone().into(),
        Some(TradeId::new("E-19700101-000000-001-998-1")),
        None,
        None,
        None,
        None,
        None,
        None,
        Some(account_id),
    );
    execution_engine.process(&filled_event);

    let phantom_position_id = PositionId::new(format!("{}-{}", instrument.id, strategy_id));
    let cache = execution_engine.cache().borrow();
    let reduce_only_order = cache
        .order(&reduce_only_order.client_order_id())
        .expect("reduce-only order should remain cached");
    let open_positions =
        cache.positions_open(None, Some(&instrument.id), None, Some(&account_id), None);

    assert_eq!(reduce_only_order.status(), OrderStatus::Filled);
    assert!(!cache.position_exists(&phantom_position_id));
    assert_eq!(open_positions.len(), 1);
    assert_eq!(open_positions[0].id, other_position_id);
    assert_eq!(open_positions[0].strategy_id, other_strategy_id);
}

#[rstest]
#[case::short_partial(OrderSide::Sell, OrderSide::Buy, 25_000, -75_000)]
#[case::short_close(OrderSide::Sell, OrderSide::Buy, 100_000, 0)]
#[case::long_partial(OrderSide::Buy, OrderSide::Sell, 25_000, 75_000)]
#[case::long_close(OrderSide::Buy, OrderSide::Sell, 100_000, 0)]
fn test_reduce_only_netting_fill_reduces_external_position(
    #[case] opening_side: OrderSide,
    #[case] reducing_side: OrderSide,
    #[case] reducing_qty: u64,
    #[case] expected_qty: i64,
    #[values(false, true)] propagate: bool,
    #[values(false, true)] index_failure: bool,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (database, control) = FailNthAddOrderDatabase::create();
    let cache = Rc::new(RefCell::new(Cache::new(None, Some(Box::new(database)))));
    let mut execution_engine =
        ExecutionEngine::new(Rc::new(RefCell::new(VirtualClock::new())), cache, None);

    let instrument = audusd_sim();
    let account_id = AccountId::test_default();
    let strategy_id = StrategyId::test_default();
    let external_strategy_id = StrategyId::external();
    register_stub_client(
        &mut execution_engine,
        account_id,
        &instrument,
        OmsType::Netting,
    );

    let open_order = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(external_strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("EXTERNAL-OPEN"))
        .side(opening_side)
        .quantity(Quantity::from(100_000))
        .build();
    add_order_and_process_fill(
        &mut execution_engine,
        &open_order,
        &instrument,
        account_id,
        "V-EXTERNAL-OPEN",
        "T-EXTERNAL-OPEN",
    );
    let external_position_id = execution_engine
        .cache()
        .borrow()
        .position_id(&open_order.client_order_id())
        .copied()
        .unwrap();
    let primary_id = ClientOrderId::from("REDUCE-PRIMARY");
    let contingent_id = ClientOrderId::from("REDUCE-CONTINGENT");
    let mut reduce_builder = OrderTestBuilder::new(OrderType::Market);
    reduce_builder
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("EXTERNAL-REDUCE"))
        .side(reducing_side)
        .quantity(Quantity::from(reducing_qty))
        .reduce_only(true);

    if propagate {
        let primary = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(strategy_id)
            .instrument_id(instrument.id)
            .client_order_id(primary_id)
            .side(reducing_side)
            .quantity(Quantity::from(reducing_qty))
            .reduce_only(true)
            .exec_algorithm_id(ExecAlgorithmId::new("TWAP"))
            .exec_spawn_id(primary_id)
            .build();
        let contingent = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(strategy_id)
            .instrument_id(instrument.id)
            .client_order_id(contingent_id)
            .side(reducing_side)
            .quantity(Quantity::from(1))
            .reduce_only(true)
            .build();
        execution_engine
            .cache()
            .borrow_mut()
            .add_order(primary, None, None, false)
            .unwrap();
        execution_engine
            .cache()
            .borrow_mut()
            .add_order(contingent, None, None, false)
            .unwrap();
        reduce_builder
            .exec_algorithm_id(ExecAlgorithmId::new("TWAP"))
            .exec_spawn_id(primary_id)
            .contingency_type(ContingencyType::Oto)
            .linked_order_ids(vec![contingent_id]);
    }

    let reduce_order = reduce_builder.build();
    let position_events = Rc::new(RefCell::new(Vec::new()));

    let handler = TypedHandler::from({
        let position_events = position_events.clone();
        move |event: &PositionEvent| position_events.borrow_mut().push(event.clone())
    });

    let topic = switchboard::get_event_position_topic(external_strategy_id);
    msgbus::subscribe_position_events(topic.into(), handler.clone(), None);
    let fills = Rc::new(RefCell::new(Vec::new()));

    let order_handler = TypedHandler::from({
        let fills = fills.clone();
        move |event: &OrderEventAny| {
            if let OrderEventAny::Filled(fill) = event {
                fills.borrow_mut().push(fill.clone());
            }
        }
    });

    let order_topic = switchboard::get_event_order_topic(strategy_id);
    msgbus::subscribe_order_events(order_topic.into(), order_handler.clone(), None);

    control.set_fail_index_order_position(index_failure);

    add_order_and_process_fill(
        &mut execution_engine,
        &reduce_order,
        &instrument,
        account_id,
        "V-EXTERNAL-REDUCE",
        "T-EXTERNAL-REDUCE",
    );
    let duplicate = fills.borrow()[0].clone();
    capture_reconciliation_logs();
    execution_engine.process(&OrderEventAny::Filled(duplicate));
    let duplicate_logs = take_reconciliation_logs();

    msgbus::unsubscribe_position_events(topic.into(), &handler);
    msgbus::unsubscribe_order_events(order_topic.into(), &order_handler);

    let cache = execution_engine.cache().borrow();
    let position = cache.position(&external_position_id).unwrap();
    let order = cache.order(&reduce_order.client_order_id()).unwrap();
    assert_eq!(position.signed_decimal_qty(), Decimal::from(expected_qty));
    assert_eq!(position.strategy_id, external_strategy_id);
    assert_eq!(position.account_id, account_id);
    assert_eq!(
        position.trade_ids,
        AHashSet::from_iter([
            TradeId::new("T-EXTERNAL-OPEN"),
            TradeId::new("T-EXTERNAL-REDUCE")
        ])
    );
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.strategy_id(), strategy_id);
    assert_eq!(order.position_id(), Some(external_position_id));
    assert_eq!(
        cache.position_id(&order.client_order_id()),
        Some(&external_position_id)
    );
    assert_eq!(
        cache.strategy_id_for_position(&external_position_id),
        Some(&external_strategy_id)
    );
    assert_eq!(
        cache.positions_total_count(
            None,
            Some(&instrument.id),
            Some(&strategy_id),
            Some(&account_id),
            None
        ),
        0
    );
    assert_eq!(
        cache.positions_total_count(None, Some(&instrument.id), None, Some(&account_id), None),
        1
    );
    assert_eq!(
        duplicate_logs,
        vec![(
            Level::Warn,
            "Duplicate fill: EXTERNAL-REDUCE trade_id=T-EXTERNAL-REDUCE already applied, skipping"
                .to_string()
        )]
    );
    let fills = fills.borrow();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].position_id, Some(external_position_id));
    assert_eq!(fills[0].strategy_id, strategy_id);
    assert_eq!(fills[0].last_qty, Quantity::from(reducing_qty));

    if propagate {
        assert_eq!(cache.position_id(&primary_id), Some(&external_position_id));
        assert_eq!(
            cache.order(&primary_id).unwrap().position_id(),
            Some(external_position_id)
        );
        let contingent_position_id = (expected_qty != 0).then_some(external_position_id);
        assert_eq!(
            cache.position_id(&contingent_id).copied(),
            contingent_position_id
        );
        assert_eq!(
            cache.order(&contingent_id).unwrap().position_id(),
            contingent_position_id
        );
    }

    let events = position_events.borrow();
    assert_eq!(events.len(), 1);

    match &events[0] {
        PositionEvent::PositionChanged(event) => {
            assert_ne!(expected_qty, 0);
            assert_eq!(event.position_id, external_position_id);
            assert_eq!(event.strategy_id, external_strategy_id);
            assert_eq!(event.account_id, account_id);
            assert_eq!(
                event.quantity.as_decimal(),
                Decimal::from(expected_qty.abs())
            );
            assert_eq!(event.last_qty, Quantity::from(reducing_qty));
        }
        PositionEvent::PositionClosed(event) => {
            assert_eq!(expected_qty, 0);
            assert_eq!(event.position_id, external_position_id);
            assert_eq!(event.strategy_id, external_strategy_id);
            assert_eq!(event.account_id, account_id);
            assert_eq!(event.quantity, Quantity::zero(0));
            assert_eq!(event.last_qty, Quantity::from(reducing_qty));
        }
        event => panic!("Unexpected position event {event:?}"),
    }

    drop(events);
    drop(fills);
    drop(order);
    drop(position);
    drop(cache);

    let voided = build_fill_void_from_cached_fill(
        &execution_engine,
        "EXTERNAL-REDUCE",
        "T-EXTERNAL-REDUCE",
        Quantity::from(reducing_qty),
    );
    execution_engine.process(&voided);
    execution_engine.process(&voided);

    let cache = execution_engine.cache().borrow();
    let position = cache.position(&external_position_id).unwrap();
    let order = cache.order(&reduce_order.client_order_id()).unwrap();
    assert_eq!(position.quantity, Quantity::from(100_000));
    assert_eq!(
        position.side,
        if opening_side == OrderSide::Buy {
            PositionSide::Long
        } else {
            PositionSide::Short
        }
    );
    assert_eq!(position.strategy_id, external_strategy_id);
    assert_eq!(position.account_id, account_id);
    assert_eq!(position.fill_voids.len(), 1);
    assert_eq!(order.filled_qty(), Quantity::zero(0));
    assert_eq!(order.strategy_id(), strategy_id);
    assert_eq!(order.position_id(), None);
    assert_eq!(order.voided_qty(), Quantity::from(reducing_qty));
    assert_eq!(
        cache.strategy_id_for_position(&external_position_id),
        Some(&external_strategy_id)
    );
}

#[rstest]
#[case::collision_before_projection(true)]
#[case::collision_after_projection(false)]
fn test_external_netting_projection_stays_unbound_on_position_collision(
    mut execution_engine: ExecutionEngine,
    #[case] collision_before_projection: bool,
) {
    let instrument = audusd_sim();
    let account_id = AccountId::test_default();
    let strategy_id = StrategyId::external();
    register_stub_client(
        &mut execution_engine,
        account_id,
        &instrument,
        OmsType::Netting,
    );
    let order = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(10_000))
        .build();
    let venue_order_id = VenueOrderId::from("PROJECTION-ORDER");
    let cache = execution_engine.cache().clone();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(&order, account_id));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        account_id,
        venue_order_id,
    ));

    let mut conflicting_instrument = instrument.clone();
    conflicting_instrument.id = InstrumentId::from(format!("{account_id}:{}", instrument.id));
    let conflicting_instrument = InstrumentAny::CurrencyPair(conflicting_instrument);
    let conflicting_id = PositionId::new(format!("{}-EXTERNAL", conflicting_instrument.id()));
    let conflicting_fill = OrderFilledSpec::builder()
        .strategy_id(strategy_id)
        .account_id(account_id)
        .instrument_id(conflicting_instrument.id())
        .position_id(conflicting_id)
        .client_order_id(ClientOrderId::from("FOREIGN-LEGACY-ORDER"))
        .last_qty(Quantity::from(2_000))
        .last_px(Price::from("1.00000"))
        .currency(Currency::USD())
        .build();
    let conflicting_position = Position::new(&conflicting_instrument, conflicting_fill);

    if collision_before_projection {
        cache
            .borrow_mut()
            .add_position(&conflicting_position, OmsType::Netting)
            .unwrap();
    }

    let projected_trade_id = TradeId::from("PROJECTED-FILL");
    let accepted = cached_order_or(&execution_engine, &order);
    let mut fill: OrderFilled =
        OrderFilledTestBuilder::new(&accepted, &InstrumentAny::CurrencyPair(instrument))
            .trade_id(projected_trade_id)
            .without_position_id()
            .last_qty(Quantity::from(4_000))
            .last_px(Price::from("1.00000"))
            .build()
            .into();
    fill.reconciliation = true;
    execution_engine.project_reconciliation_fill(&fill);

    let mut cache = cache.borrow_mut();
    if !collision_before_projection {
        cache
            .add_position(&conflicting_position, OmsType::Netting)
            .unwrap();
    }

    cache.clear_index();
    cache.build_index();
    drop(cache);

    fill.event_id = UUID4::new();
    fill.last_px = Price::from("1.10000");
    fill.reconciliation = false;
    execution_engine.process(&OrderEventAny::Filled(fill));

    let client_order_id = order.client_order_id();
    let cache = execution_engine.cache().borrow();
    let projected_order = cache.order(&client_order_id).unwrap();
    assert_eq!(projected_order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(projected_order.filled_qty(), Quantity::from(4_000));
    assert_eq!(projected_order.last_trade_id(), Some(projected_trade_id));
    assert_eq!(projected_order.avg_px(), Some(dec!(1.10)));
    assert_eq!(cache.position_id(&client_order_id), None);
    assert_eq!(
        cache.position_ref(&conflicting_id).unwrap().quantity,
        Quantity::from(2_000)
    );
}

#[rstest]
fn test_external_netting_routes_follow_on_fills_by_account(
    mut execution_engine: ExecutionEngine,
    #[values(OmsType::Netting, OmsType::Unspecified)] oms_type: OmsType,
) {
    let instrument = audusd_sim();
    let legacy_account = AccountId::test_default();
    let scoped_account = AccountId::from("SIM-SCOPED");
    let strategy_id = StrategyId::external();
    let legacy_id = PositionId::new(format!("{}-{strategy_id}", instrument.id));
    register_stub_client(&mut execution_engine, legacy_account, &instrument, oms_type);
    let opening_order = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("LEGACY-OPEN"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(10_000))
        .build();
    let instrument_any = InstrumentAny::CurrencyPair(instrument.clone());
    let legacy_fill = OrderFilledTestBuilder::new(&opening_order, &instrument_any)
        .account_id(legacy_account)
        .position_id(legacy_id)
        .trade_id(TradeId::from("T-LEGACY-OPEN"))
        .build();
    let cache = execution_engine.cache().clone();
    cache
        .borrow_mut()
        .add_position(
            &Position::new(&instrument_any, legacy_fill.into()),
            OmsType::Netting,
        )
        .unwrap();
    cache
        .borrow_mut()
        .add_account(AccountAny::Cash(cash_account_for(scoped_account)))
        .unwrap();

    for (account_id, expected_id, buy_qty, final_qty, suffix) in [
        (legacy_account, Some(legacy_id), 2_000, 11_000, "LEGACY"),
        (scoped_account, None, 8_000, 7_000, "SCOPED"),
    ] {
        let buy_id = ClientOrderId::new(format!("BUY-{suffix}"));
        let buy = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(strategy_id)
            .instrument_id(instrument.id)
            .client_order_id(buy_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from(buy_qty))
            .build();
        add_order_and_process_fill(
            &mut execution_engine,
            &buy,
            &instrument,
            account_id,
            &format!("V-{buy_id}"),
            buy_id.as_str(),
        );
        let position_id = cache
            .borrow()
            .order(&buy_id)
            .unwrap()
            .position_id()
            .unwrap();

        if let Some(expected_id) = expected_id {
            assert_eq!(position_id, expected_id);
        } else {
            assert_ne!(position_id, legacy_id);
        }

        let sell_id = ClientOrderId::new(format!("SELL-{suffix}"));
        let sell = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(StrategyId::test_default())
            .instrument_id(instrument.id)
            .client_order_id(sell_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1_000))
            .reduce_only(true)
            .build();
        add_order_and_process_fill(
            &mut execution_engine,
            &sell,
            &instrument,
            account_id,
            &format!("V-{sell_id}"),
            sell_id.as_str(),
        );

        let cache = cache.borrow();
        let position = cache.position_ref(&position_id).unwrap();
        assert_eq!(position.account_id, account_id);
        assert_eq!(position.quantity, Quantity::from(final_qty));
        assert_eq!(cache.oms_type(&position_id), Some(OmsType::Netting));
        assert_eq!(cache.position_id(&sell_id), Some(&position_id));
        assert_eq!(
            position.events.last().unwrap().trade_id.as_str(),
            sell_id.as_str()
        );
    }

    assert_eq!(
        cache.borrow().position_ref(&legacy_id).unwrap().quantity,
        Quantity::from(11_000)
    );
}

#[rstest]
#[case::owner(AccountId::test_default(), false, true)]
#[case::other_account(AccountId::from("SIM-OTHER"), false, false)]
#[case::legacy_collision(AccountId::test_default(), true, false)]
fn test_submit_order_with_scoped_external_netting_position(
    mut execution_engine: ExecutionEngine,
    #[case] client_account: AccountId,
    #[case] legacy_collision: bool,
    #[case] dispatched: bool,
    #[values(OmsType::Netting, OmsType::Unspecified)] oms_type: OmsType,
    #[values(false, true)] submit_list: bool,
) {
    let instrument = audusd_sim();
    let owner = AccountId::test_default();
    let client_id = ClientId::from("STUB");
    let strategy_id = StrategyId::external();
    register_stub_client(&mut execution_engine, client_account, &instrument, oms_type);

    let opening = OrderTestBuilder::new(OrderType::Market)
        .client_order_id(ClientOrderId::from("O-EXTERNAL-OPEN"))
        .instrument_id(instrument.id)
        .strategy_id(strategy_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(10_000))
        .build();
    add_order_and_process_fill(
        &mut execution_engine,
        &opening,
        &instrument,
        owner,
        "V-EXTERNAL-OPEN",
        "T-EXTERNAL-OPEN",
    );
    let position_id = *execution_engine
        .cache()
        .borrow()
        .position_id(&opening.client_order_id())
        .unwrap();
    assert_ne!(
        position_id,
        PositionId::new(format!("{}-{strategy_id}", instrument.id))
    );

    let mut target = instrument.clone();
    if legacy_collision {
        target.id = InstrumentId::from(format!("{owner}:{}", instrument.id));
        execution_engine
            .cache()
            .borrow_mut()
            .add_instrument(target.clone().into())
            .unwrap();
        assert_eq!(
            position_id,
            PositionId::new(format!("{}-EXTERNAL", target.id))
        );
    }

    let order = OrderTestBuilder::new(OrderType::Market)
        .client_order_id(ClientOrderId::from("O-EXTERNAL-REDUCE"))
        .instrument_id(target.id)
        .strategy_id(strategy_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(1_000))
        .reduce_only(true)
        .build();

    let cmd = if submit_list {
        let list = OrderList::new(
            OrderListId::from("L-EXTERNAL-REDUCE"),
            target.id,
            strategy_id,
            vec![order.client_order_id()],
            UnixNanos::default(),
        );

        TradingCommand::SubmitOrderList(SubmitOrderList::new(
            order.trader_id(),
            Some(client_id),
            strategy_id,
            list,
            vec![order.init_event().clone()],
            None,
            Some(position_id),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
    } else {
        TradingCommand::SubmitOrder(SubmitOrder::from_order(
            &order,
            order.trader_id(),
            Some(client_id),
            Some(position_id),
            UUID4::new(),
            UnixNanos::default(),
        ))
    };

    execution_engine.execute(cmd);

    let cache = execution_engine.cache().borrow();
    let order_id = order.client_order_id();
    let cached = cache.order(&order_id).unwrap();
    assert_eq!(cache.is_order_dispatched(&order_id), dispatched);

    if dispatched {
        assert_eq!(cached.status(), OrderStatus::Initialized);
        assert_eq!(cache.position_id(&order_id), Some(&position_id));
    } else {
        let OrderEventAny::Denied(denied) = cached.last_event() else {
            panic!("Expected the client to be denied use of an incompatible position");
        };

        if legacy_collision {
            assert_eq!(
                denied.reason.as_str(),
                format!(
                    "INVALID_POSITION_ID: {position_id}; position belongs to {}, order targets {}",
                    instrument.id, target.id,
                )
            );
        } else {
            assert!(denied.reason.starts_with("INVALID_POSITION_ID:"));
        }
    }
}

#[rstest]
fn test_external_netting_reduce_only_fill_leaves_two_open_positions_unresolved(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    let account_id = AccountId::test_default();
    let strategy_id = StrategyId::external();
    register_stub_client(
        &mut execution_engine,
        account_id,
        &instrument,
        OmsType::Netting,
    );
    let cache = execution_engine.cache().clone();
    let scoped_id = cache
        .borrow()
        .external_netting_position_id(instrument.id, account_id)
        .unwrap();
    let legacy_id = PositionId::new(format!("{}-EXTERNAL", instrument.id));

    let positions = [
        (scoped_id, OrderSide::Sell, "SCOPED-OPEN"),
        (legacy_id, OrderSide::Buy, "LEGACY-OPEN"),
    ]
    .map(|(position_id, side, opening)| {
        let fill = OrderFilledSpec::builder()
            .strategy_id(strategy_id)
            .instrument_id(instrument.id)
            .account_id(account_id)
            .client_order_id(ClientOrderId::from(opening))
            .trade_id(TradeId::from(opening))
            .order_side(side)
            .position_id(position_id)
            .last_qty(Quantity::from(10_000))
            .build();
        let position = Position::new(&instrument.clone().into(), fill);
        cache
            .borrow_mut()
            .add_position(&position, OmsType::Netting)
            .unwrap();
        position
    });

    let order = OrderTestBuilder::new(OrderType::Market)
        .client_order_id(ClientOrderId::from("EXTERNAL-REDUCE"))
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(1_000))
        .reduce_only(true)
        .build();
    add_order_and_process_fill(
        &mut execution_engine,
        &order,
        &instrument,
        account_id,
        "V-REDUCE",
        "T-REDUCE",
    );

    let cache = cache.borrow();
    let order_id = order.client_order_id();
    let cached_order = cache.order_ref(&order_id).unwrap();
    assert_eq!(cached_order.status(), OrderStatus::Accepted);
    assert!(cached_order.filled_qty().is_zero());
    assert_eq!(cache.position_id(&order_id), None);

    for before in positions {
        let after = cache.position_ref(&before.id).unwrap();
        assert_eq!(after.signed_decimal_qty(), before.signed_decimal_qty());
        assert_eq!(after.events, before.events);
    }
}

#[rstest]
#[case::filled(60_000, OrderStatus::Filled)]
#[case::remaining_exceeds_position(150_000, OrderStatus::PartiallyFilled)]
fn test_reduce_only_netting_external_partial_fills_and_successive_orders(
    mut execution_engine: ExecutionEngine,
    #[case] order_qty: u64,
    #[case] expected_status: OrderStatus,
) {
    let instrument = audusd_sim();
    let account_id = AccountId::test_default();
    let external_strategy_id = StrategyId::external();
    register_stub_client(
        &mut execution_engine,
        account_id,
        &instrument,
        OmsType::Netting,
    );
    let open_order = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(external_strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("EXTERNAL-OPEN"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .build();
    add_order_and_process_fill(
        &mut execution_engine,
        &open_order,
        &instrument,
        account_id,
        "V-OPEN",
        "T-OPEN",
    );
    let position_id = *execution_engine
        .cache()
        .borrow()
        .position_id(&open_order.client_order_id())
        .unwrap();
    let reduce_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("EXTERNAL-REDUCE"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(order_qty))
        .reduce_only(true)
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            reduce_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            false,
        )
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(&reduce_order, account_id));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &reduce_order,
        account_id,
        VenueOrderId::from("V-REDUCE"),
    ));

    for (trade_id, qty, expected_qty) in [
        ("T-REDUCE-1", 25_000, -75_000),
        ("T-REDUCE-2", 35_000, -40_000),
    ] {
        let fill = OrderFilledTestBuilder::new(
            &cached_order_or(&execution_engine, &reduce_order),
            &instrument.clone().into(),
        )
        .trade_id(TradeId::new(trade_id))
        .account_id(account_id)
        .last_qty(Quantity::from(qty))
        .without_position_id()
        .build();
        execution_engine.process(&fill);
        execution_engine.process(&fill);
        let cache = execution_engine.cache().borrow();
        assert_eq!(
            cache.position(&position_id).unwrap().signed_decimal_qty(),
            Decimal::from(expected_qty)
        );
        assert_eq!(
            cache.position_id(&reduce_order.client_order_id()),
            Some(&position_id)
        );
    }

    let close_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("EXTERNAL-CLOSE"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(40_000))
        .reduce_only(true)
        .build();
    add_order_and_process_fill(
        &mut execution_engine,
        &close_order,
        &instrument,
        account_id,
        "V-CLOSE",
        "T-CLOSE",
    );
    execution_engine.cache().borrow_mut().build_index();

    let cache = execution_engine.cache().borrow();
    let position = cache.position(&position_id).unwrap();
    let order = cache.order(&reduce_order.client_order_id()).unwrap();
    let close = cache.order(&close_order.client_order_id()).unwrap();
    assert_eq!(position.side, PositionSide::Flat);
    assert_eq!(position.quantity, Quantity::zero(0));
    assert_eq!(position.strategy_id, external_strategy_id);
    assert_eq!(
        position.trade_ids,
        AHashSet::from_iter(["T-OPEN", "T-REDUCE-1", "T-REDUCE-2", "T-CLOSE"].map(TradeId::new))
    );
    assert_eq!(order.status(), expected_status);
    assert_eq!(order.filled_qty(), Quantity::from(60_000));
    assert_eq!(order.position_id(), Some(position_id));
    assert_eq!(close.status(), OrderStatus::Filled);
    assert_eq!(close.position_id(), Some(position_id));
    assert_eq!(
        cache.position_id(&order.client_order_id()),
        Some(&position_id)
    );
    assert_eq!(
        cache.position_id(&close.client_order_id()),
        Some(&position_id)
    );
    assert_eq!(
        cache.strategy_id_for_position(&position_id),
        Some(&external_strategy_id)
    );
    assert_eq!(
        cache.positions_total_count(
            None,
            Some(&instrument.id),
            Some(&order.strategy_id()),
            Some(&account_id),
            None
        ),
        0
    );
    assert_eq!(
        cache
            .orders_for_position(&position_id)
            .iter()
            .map(|order| order.client_order_id())
            .collect::<AHashSet<_>>(),
        AHashSet::from_iter([
            open_order.client_order_id(),
            reduce_order.client_order_id(),
            close_order.client_order_id()
        ])
    );
    drop(close);
    drop(order);
    drop(position);
    drop(cache);
    assert!(execution_engine.cache().borrow_mut().check_integrity());
}

#[allow(
    clippy::too_many_arguments,
    reason = "rstest strips function attributes; cases parameterize identity, safety, and ambiguity"
)]
mod external_candidates {
    use super::*;

    #[rstest]
    #[case::account(
        audusd_sim(),
        AccountId::from("OTHER-001"),
        OrderSide::Sell,
        100_000,
        1,
        OmsType::Netting,
        75_000
    )]
    #[case::instrument(
        gbpusd_sim(),
        AccountId::test_default(),
        OrderSide::Sell,
        100_000,
        1,
        OmsType::Netting,
        75_000
    )]
    #[case::side(
        audusd_sim(),
        AccountId::test_default(),
        OrderSide::Buy,
        100_000,
        1,
        OmsType::Netting,
        75_000
    )]
    #[case::quantity(
        audusd_sim(),
        AccountId::test_default(),
        OrderSide::Sell,
        10_000,
        1,
        OmsType::Netting,
        100_000
    )]
    #[case::ambiguous(
        audusd_sim(),
        AccountId::test_default(),
        OrderSide::Sell,
        100_000,
        2,
        OmsType::Netting,
        100_000
    )]
    #[case::hedging(
        audusd_sim(),
        AccountId::test_default(),
        OrderSide::Sell,
        100_000,
        1,
        OmsType::Hedging,
        75_000
    )]
    fn test_reduce_only_netting_external_fallback_filters_candidates(
        mut execution_engine: ExecutionEngine,
        #[case] position_instrument: CurrencyPair,
        #[case] position_account: AccountId,
        #[case] position_side: OrderSide,
        #[case] position_qty: u64,
        #[case] position_count: usize,
        #[case] position_oms: OmsType,
        #[case] expected_matching_qty: u64,
        #[values(false, true)] with_matching: bool,
    ) {
        let instrument = audusd_sim();
        let account_id = AccountId::test_default();
        register_stub_client(
            &mut execution_engine,
            account_id,
            &instrument,
            OmsType::Netting,
        );
        let mut positions = Vec::new();

        for index in 0..position_count {
            let open_order = OrderTestBuilder::new(OrderType::Market)
                .strategy_id(StrategyId::external())
                .instrument_id(position_instrument.id)
                .client_order_id(ClientOrderId::from(format!("EXTERNAL-OPEN-{index}")))
                .side(position_side)
                .quantity(Quantity::from(position_qty))
                .build();
            let fill =
                OrderFilledTestBuilder::new(&open_order, &position_instrument.clone().into())
                    .trade_id(TradeId::new(format!("T-OPEN-{index}")))
                    .account_id(position_account)
                    .position_id(PositionId::new(format!("EXTERNAL-{index}")))
                    .build();
            let position = Position::new(&position_instrument.clone().into(), fill.into());
            execution_engine
                .cache()
                .borrow_mut()
                .add_position(&position, position_oms)
                .unwrap();
            positions.push(position);
        }

        let matching_order_id = with_matching.then(|| {
            let open_order = OrderTestBuilder::new(OrderType::Market)
                .strategy_id(StrategyId::external())
                .instrument_id(instrument.id)
                .client_order_id(ClientOrderId::from("MATCHING-OPEN"))
                .side(OrderSide::Sell)
                .quantity(Quantity::from(100_000))
                .build();
            add_order_and_process_fill(
                &mut execution_engine,
                &open_order,
                &instrument,
                account_id,
                "V-MATCHING",
                "T-MATCHING",
            );
            open_order.client_order_id()
        });

        let reduce_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from("EXTERNAL-REDUCE"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(25_000))
            .reduce_only(true)
            .build();
        add_order_and_process_fill(
            &mut execution_engine,
            &reduce_order,
            &instrument,
            account_id,
            "V-REDUCE",
            "T-REDUCE",
        );

        let cache = execution_engine.cache().borrow();
        assert_eq!(
            cache.positions_total_count(None, None, None, None, None),
            position_count + usize::from(with_matching)
        );
        assert!(!cache.position_exists(&PositionId::new(format!(
            "{}-{}",
            instrument.id,
            reduce_order.strategy_id()
        ))));

        for position in positions {
            assert_eq!(
                serde_json::to_value(&*cache.position(&position.id).unwrap()).unwrap(),
                serde_json::to_value(&position).unwrap()
            );
        }

        if let Some(matching_order_id) = matching_order_id {
            let matching_position_id = *cache.position_id(&matching_order_id).unwrap();
            assert_eq!(
                cache.position(&matching_position_id).unwrap().quantity,
                Quantity::from(expected_matching_qty)
            );
        }
    }
}

#[rstest]
fn test_netting_non_reduce_only_fill_does_not_reduce_external_position(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    let account_id = AccountId::test_default();
    register_stub_client(
        &mut execution_engine,
        account_id,
        &instrument,
        OmsType::Netting,
    );
    let external_order = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(StrategyId::external())
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("EXTERNAL-OPEN"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .build();
    add_order_and_process_fill(
        &mut execution_engine,
        &external_order,
        &instrument,
        account_id,
        "V-EXTERNAL",
        "T-EXTERNAL",
    );
    let strategy_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("STRATEGY-OPEN"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(25_000))
        .build();
    add_order_and_process_fill(
        &mut execution_engine,
        &strategy_order,
        &instrument,
        account_id,
        "V-STRATEGY",
        "T-STRATEGY",
    );

    let cache = execution_engine.cache().borrow();
    let external_id = *cache
        .position_id(&external_order.client_order_id())
        .unwrap();

    let strategy_id = PositionId::new(format!(
        "{}-{}",
        instrument.id,
        strategy_order.strategy_id()
    ));
    assert_eq!(
        cache.position(&external_id).unwrap().signed_decimal_qty(),
        dec!(-100_000)
    );
    assert_eq!(
        cache.position(&strategy_id).unwrap().signed_decimal_qty(),
        dec!(25_000)
    );
    assert_eq!(
        cache
            .order(&strategy_order.client_order_id())
            .unwrap()
            .position_id(),
        Some(strategy_id)
    );
}

#[rstest]
#[case::quantity(OrderSide::Buy, 125_000, AccountId::test_default(), false)]
#[case::side(OrderSide::Sell, 25_000, AccountId::test_default(), false)]
#[case::account(OrderSide::Buy, 25_000, AccountId::from("OTHER-001"), false)]
#[case::closed(OrderSide::Buy, 25_000, AccountId::test_default(), true)]
fn test_reduce_only_netting_cached_external_position_validates_economic_fills(
    mut execution_engine: ExecutionEngine,
    #[case] reduce_side: OrderSide,
    #[case] reduce_qty: u64,
    #[case] reduce_account: AccountId,
    #[case] closed: bool,
    #[values(false, true)] project: bool,
) {
    let instrument = audusd_sim();
    let account_id = AccountId::test_default();
    let external_strategy_id = StrategyId::external();
    register_stub_client(
        &mut execution_engine,
        account_id,
        &instrument,
        OmsType::Netting,
    );
    let open_order = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(external_strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("EXTERNAL-OPEN"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .build();
    add_order_and_process_fill(
        &mut execution_engine,
        &open_order,
        &instrument,
        account_id,
        "V-OPEN",
        "T-OPEN",
    );
    let position_id = *execution_engine
        .cache()
        .borrow()
        .position_id(&open_order.client_order_id())
        .unwrap();

    if closed {
        let close_order = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(external_strategy_id)
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from("EXTERNAL-CLOSE"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100_000))
            .build();
        add_order_and_process_fill(
            &mut execution_engine,
            &close_order,
            &instrument,
            account_id,
            "V-CLOSE",
            "T-CLOSE",
        );
    }

    let position_before = execution_engine
        .cache()
        .borrow()
        .position_owned(&position_id)
        .unwrap();
    let reduce_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("EXTERNAL-REDUCE"))
        .side(reduce_side)
        .quantity(Quantity::from(reduce_qty))
        .reduce_only(true)
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            reduce_order.clone(),
            Some(position_id),
            Some(ClientId::from("STUB")),
            false,
        )
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(
        &reduce_order,
        reduce_account,
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &reduce_order,
        reduce_account,
        VenueOrderId::from("V-REDUCE"),
    ));
    let order_before = cached_order_or(&execution_engine, &reduce_order);
    let mut fill: OrderFilled = OrderFilledTestBuilder::new(&order_before, &instrument.into())
        .account_id(reduce_account)
        .trade_id(TradeId::new("T-REDUCE"))
        .without_position_id()
        .build()
        .into();
    let mut expected_order = order_before;

    if project {
        execution_engine.project_reconciliation_fill(&fill);
        fill.position_id = Some(position_id);
        expected_order.apply(OrderEventAny::Filled(fill)).unwrap();
    } else {
        execution_engine.process(&OrderEventAny::Filled(fill));
    }

    let cache = execution_engine.cache().borrow();
    assert_eq!(
        serde_json::to_value(&*cache.order(&reduce_order.client_order_id()).unwrap()).unwrap(),
        serde_json::to_value(&expected_order).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&*cache.position(&position_id).unwrap()).unwrap(),
        serde_json::to_value(&position_before).unwrap()
    );
    assert_eq!(
        cache.position_id(&reduce_order.client_order_id()),
        Some(&position_id)
    );
    assert_eq!(
        cache.strategy_id_for_position(&position_id),
        Some(&external_strategy_id)
    );
}

#[rstest]
fn test_reduce_only_netting_fill_updates_own_open_position(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let account_id = AccountId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    register_stub_client(
        &mut execution_engine,
        account_id,
        &instrument,
        OmsType::Netting,
    );

    let open_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-997-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    add_order_and_process_fill(
        &mut execution_engine,
        &open_order,
        &instrument,
        account_id,
        "V-001",
        "E-19700101-000000-001-997-1",
    );

    let external_order = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(StrategyId::external())
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("EXTERNAL-OPEN"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(200_000))
        .build();
    add_order_and_process_fill(
        &mut execution_engine,
        &external_order,
        &instrument,
        account_id,
        "V-EXTERNAL",
        "T-EXTERNAL",
    );

    let reduce_only_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-996-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(25_000))
        .reduce_only(true)
        .build();

    add_order_and_process_fill(
        &mut execution_engine,
        &reduce_only_order,
        &instrument,
        account_id,
        "V-002",
        "E-19700101-000000-001-996-1",
    );

    let position_id = PositionId::new(format!("{}-{}", instrument.id, strategy_id));
    let cache = execution_engine.cache().borrow();
    let position = cache
        .position(&position_id)
        .expect("own NETTING position should remain cached");
    let reduce_only_order = cache
        .order(&reduce_only_order.client_order_id())
        .expect("reduce-only order should remain cached");

    assert_eq!(reduce_only_order.status(), OrderStatus::Filled);
    assert_eq!(position.quantity, Quantity::from(75_000));
    assert_eq!(position.side, PositionSide::Long);
    assert_eq!(
        cache
            .positions_open(None, Some(&instrument.id), None, Some(&account_id), None)
            .len(),
        2,
    );
    let external_position_id = *cache
        .position_id(&external_order.client_order_id())
        .unwrap();
    assert_eq!(
        cache.position(&external_position_id).unwrap().quantity,
        Quantity::from(200_000)
    );
    let external_before =
        serde_json::to_value(&*cache.position(&external_position_id).unwrap()).unwrap();
    let reduce_order_id = reduce_only_order.client_order_id();
    drop(reduce_only_order);
    drop(position);
    drop(cache);

    let voided = build_fill_void_from_cached_fill(
        &execution_engine,
        reduce_order_id.as_str(),
        "E-19700101-000000-001-996-1",
        Quantity::from(25_000),
    );
    execution_engine.process(&voided);

    let cache = execution_engine.cache().borrow();
    let position = cache.position(&position_id).unwrap();
    let order = cache.order(&reduce_order_id).unwrap();
    assert_eq!(position.quantity, Quantity::from(100_000));
    assert_eq!(position.side, PositionSide::Long);
    assert_eq!(position.strategy_id, strategy_id);
    assert_eq!(position.account_id, account_id);
    assert_eq!(position.fill_voids.len(), 1);
    assert_eq!(order.filled_qty(), Quantity::zero(0));
    assert_eq!(order.voided_qty(), Quantity::from(25_000));
    assert_eq!(
        serde_json::to_value(&*cache.position(&external_position_id).unwrap()).unwrap(),
        external_before
    );
}

#[rstest]
#[case::no_external(false)]
#[case::external(true)]
fn test_reduce_only_netting_fill_does_not_reopen_closed_position(
    mut execution_engine: ExecutionEngine,
    #[case] with_external: bool,
) {
    let trader_id = TraderId::test_default();
    let account_id = AccountId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    register_stub_client(
        &mut execution_engine,
        account_id,
        &instrument,
        OmsType::Netting,
    );

    let open_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-995-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let close_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-994-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .build();

    add_order_and_process_fill(
        &mut execution_engine,
        &open_order,
        &instrument,
        account_id,
        "V-001",
        "E-19700101-000000-001-995-1",
    );
    add_order_and_process_fill(
        &mut execution_engine,
        &close_order,
        &instrument,
        account_id,
        "V-002",
        "E-19700101-000000-001-994-1",
    );

    let external_order_id = with_external.then(|| {
        let external_order = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(StrategyId::external())
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from("EXTERNAL-OPEN"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(200_000))
            .build();
        add_order_and_process_fill(
            &mut execution_engine,
            &external_order,
            &instrument,
            account_id,
            "V-EXTERNAL",
            "T-EXTERNAL",
        );
        external_order.client_order_id()
    });

    let reduce_only_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-993-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(25_000))
        .reduce_only(true)
        .build();

    add_order_and_process_fill(
        &mut execution_engine,
        &reduce_only_order,
        &instrument,
        account_id,
        "V-003",
        "E-19700101-000000-001-993-1",
    );

    let position_id = PositionId::new(format!("{}-{}", instrument.id, strategy_id));
    let cache = execution_engine.cache().borrow();
    let position = cache
        .position(&position_id)
        .expect("closed NETTING position should remain cached");
    let reduce_only_order = cache
        .order(&reduce_only_order.client_order_id())
        .expect("reduce-only order should remain cached");

    assert_eq!(reduce_only_order.status(), OrderStatus::Filled);
    assert!(position.is_closed());
    assert_eq!(position.quantity, Quantity::from(0));
    assert_eq!(
        cache
            .positions_open(None, Some(&instrument.id), None, Some(&account_id), None)
            .len(),
        usize::from(with_external),
    );
    assert_eq!(
        cache
            .positions_closed(None, Some(&instrument.id), None, Some(&account_id), None)
            .len(),
        1,
    );

    if let Some(external_order_id) = external_order_id {
        let external_position_id = *cache.position_id(&external_order_id).unwrap();
        assert_eq!(
            cache.position(&external_position_id).unwrap().quantity,
            Quantity::from(175_000)
        );
        assert_eq!(reduce_only_order.position_id(), Some(external_position_id));
    }
}

#[rstest]
fn test_reduce_only_hedging_fill_without_position_id_reduces_unique_position(
    mut execution_engine: ExecutionEngine,
) {
    let account_id = AccountId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    register_stub_client(
        &mut execution_engine,
        account_id,
        &instrument,
        OmsType::Hedging,
    );

    let open_order = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("HEDGE-OPEN"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    add_order_and_process_fill(
        &mut execution_engine,
        &open_order,
        &instrument,
        account_id,
        "V-HEDGE-OPEN",
        "T-HEDGE-OPEN",
    );

    let position_id = execution_engine.cache().borrow().positions_open(
        None,
        Some(&instrument.id),
        Some(&strategy_id),
        Some(&account_id),
        None,
    )[0]
    .id;
    let reduce_order = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("HEDGE-REDUCE"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(25_000))
        .reduce_only(true)
        .build();
    add_order_and_process_fill(
        &mut execution_engine,
        &reduce_order,
        &instrument,
        account_id,
        "V-HEDGE-REDUCE",
        "T-HEDGE-REDUCE",
    );

    let cache = execution_engine.cache().borrow();
    let position = cache
        .position(&position_id)
        .expect("hedging position should remain cached");
    let reduce_order = cache
        .order(&reduce_order.client_order_id())
        .expect("reduce-only order should remain cached");

    assert_eq!(reduce_order.status(), OrderStatus::Filled);
    assert_eq!(reduce_order.position_id(), Some(position_id));
    assert_eq!(position.side, PositionSide::Long);
    assert_eq!(position.quantity, Quantity::from(75_000));
    assert_eq!(
        cache.positions_total_count(
            None,
            Some(&instrument.id),
            Some(&strategy_id),
            Some(&account_id),
            None,
        ),
        1,
    );
}

#[rstest]
#[case::other_strategy(0, 1, 100_000)]
#[case::too_small(1, 0, 25_000)]
#[case::ambiguous(2, 0, 100_000)]
fn test_reduce_only_hedging_fill_without_position_id_does_not_mutate_unsafe_candidates(
    mut execution_engine: ExecutionEngine,
    #[case] strategy_position_count: usize,
    #[case] other_position_count: usize,
    #[case] position_qty: u64,
) {
    let account_id = AccountId::test_default();
    let strategy_id = StrategyId::test_default();
    let other_strategy_id = StrategyId::from("OTHER-002");
    let instrument = audusd_sim();

    register_stub_client(
        &mut execution_engine,
        account_id,
        &instrument,
        OmsType::Hedging,
    );

    for (owner, count, prefix) in [
        (strategy_id, strategy_position_count, "OWN"),
        (other_strategy_id, other_position_count, "OTHER"),
    ] {
        for index in 0..count {
            let open_order = OrderTestBuilder::new(OrderType::Market)
                .strategy_id(owner)
                .instrument_id(instrument.id)
                .client_order_id(ClientOrderId::from(format!("{prefix}-OPEN-{index}")))
                .side(OrderSide::Buy)
                .quantity(Quantity::from(position_qty))
                .build();
            add_order_and_process_fill(
                &mut execution_engine,
                &open_order,
                &instrument,
                account_id,
                &format!("V-{prefix}-{index}"),
                &format!("T-{prefix}-{index}"),
            );
        }
    }

    let positions_before = execution_engine
        .cache()
        .borrow()
        .positions_open(None, Some(&instrument.id), None, Some(&account_id), None)
        .into_iter()
        .map(|position| {
            (
                position.id,
                position.strategy_id,
                position.side,
                position.quantity,
            )
        })
        .collect::<Vec<_>>();
    let reduce_order = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("HEDGE-UNSAFE-REDUCE"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(50_000))
        .reduce_only(true)
        .build();
    add_order_and_process_fill(
        &mut execution_engine,
        &reduce_order,
        &instrument,
        account_id,
        "V-HEDGE-UNSAFE-REDUCE",
        "T-HEDGE-UNSAFE-REDUCE",
    );

    let cache = execution_engine.cache().borrow();
    let reduce_order = cache
        .order(&reduce_order.client_order_id())
        .expect("reduce-only order should remain cached");

    assert_eq!(reduce_order.status(), OrderStatus::Filled);
    assert_eq!(
        cache.positions_total_count(None, Some(&instrument.id), None, Some(&account_id), None),
        positions_before.len(),
    );

    for (position_id, owner, side, quantity) in positions_before {
        let position = cache
            .position(&position_id)
            .expect("existing position should remain cached");
        assert_eq!(position.strategy_id, owner);
        assert_eq!(position.side, side);
        assert_eq!(position.quantity, quantity);
    }
}

fn register_stub_client(
    execution_engine: &mut ExecutionEngine,
    account_id: AccountId,
    instrument: &CurrencyPair,
    oms_type: OmsType,
) {
    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        oms_type,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();
}

fn add_order_and_process_fill(
    execution_engine: &mut ExecutionEngine,
    order: &OrderAny,
    instrument: &CurrencyPair,
    account_id: AccountId,
    venue_order_id: &str,
    trade_id: &str,
) {
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let submitted_event = TestOrderEventStubs::submitted(order, account_id);
    execution_engine.process(&submitted_event);

    let accepted_event =
        TestOrderEventStubs::accepted(order, account_id, VenueOrderId::from(venue_order_id));
    execution_engine.process(&accepted_event);

    let cached_order = cached_order_or(execution_engine, order);
    let filled_event = OrderFilledTestBuilder::new(&cached_order, &instrument.clone().into())
        .trade_id(TradeId::new(trade_id))
        .account_id(account_id)
        .without_position_id()
        .build();
    execution_engine.process(&filled_event);
}

//CAN CHECK THIS TEST
#[rstest]
fn test_handle_updated_order_event(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(10_000))
        .price(Price::from_str("10.0").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let order_submitted_event = TestOrderEventStubs::submitted(&order, account_id);
    execution_engine.process(&order_submitted_event);

    let order_accepted_event =
        TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("V-001"));
    execution_engine.process(&order_accepted_event);

    let order_pending_update_event = OrderEventAny::PendingUpdate(build_order_pending_update(
        trader_id,
        strategy_id,
        instrument.id,
        order.client_order_id(),
        account_id,
        Some(VenueOrderId::from("V-001")),
    ));
    execution_engine.process(&order_pending_update_event);

    // Get order from cache and check venue_order_id
    {
        let cache = execution_engine.cache().borrow();
        let cached_order = cache
            .order(&order.client_order_id())
            .expect("Order should exist in cache");
        assert_eq!(
            cached_order.venue_order_id(),
            Some(VenueOrderId::from("V-001")),
            "Order should have correct venue_order_id"
        );
    }

    let new_venue_id = VenueOrderId::from("1");
    let order_updated_event = OrderEventAny::Updated(build_order_updated(
        trader_id,
        strategy_id,
        instrument.id,
        order.client_order_id(),
        order.quantity(),
        Some(new_venue_id),
        Some(account_id),
        order.price(),
        None,  // trigger_price
        None,  // protection_price
        false, // is_quote_quantity
    ));
    execution_engine.process(&order_updated_event);

    let cache = execution_engine.cache().borrow();
    let cached_order = cache
        .order(&order.client_order_id())
        .expect("Order should exist in cache");
    assert_eq!(
        cached_order.venue_order_id(),
        Some(new_venue_id),
        "Order should update venue_order_id from the OrderUpdated event"
    );
}

#[rstest]
fn test_submit_market_should_not_add_to_own_book() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: true,
        snapshot_orders: true,
        snapshot_positions: true,
        manage_own_order_books: true, // Enable own order book management
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let cache = execution_engine.cache().borrow();
    let own_order_book = cache.own_order_book(&order.instrument_id());

    assert!(
        own_order_book.is_none(),
        "Market orders should not be added to own order book even when order book management is enabled"
    );
}

#[rstest]
#[case::fok(TimeInForce::Fok, false)]
#[case::ioc(TimeInForce::Ioc, false)]
#[case::quote_quantity(TimeInForce::Gtc, true)]
fn test_submit_ineligible_order_should_not_add_to_own_book(
    #[case] time_in_force: TimeInForce,
    #[case] quote_quantity: bool,
) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: true,
        snapshot_orders: true,
        snapshot_positions: true,
        manage_own_order_books: true, // Enable own order book management
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("10.0").unwrap())
        .time_in_force(time_in_force)
        .quote_quantity(quote_quantity)
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let cache = execution_engine.cache().borrow();
    let own_order_book = cache.own_order_book(&order.instrument_id());

    assert!(
        own_order_book.is_none(),
        "Order with {time_in_force} time in force and quote_quantity={quote_quantity} should not be added to own order book"
    );
}

#[rstest]
#[case::applied(VenueOrderId::from("V-001"), OrderStatus::Accepted)]
#[case::failed_ownership_check(VenueOrderId::from("V-OWNED"), OrderStatus::Submitted)]
fn test_order_events_do_not_create_own_book_when_management_disabled(
    #[case] venue_order_id: VenueOrderId,
    #[case] expected_status: OrderStatus,
) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let config = ExecutionEngineConfig {
        manage_own_order_books: false,
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_venue_order_id(
            &ClientOrderId::from("O-OWNER"),
            &VenueOrderId::from("V-OWNED"),
            false,
        )
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    execution_engine.process(&TestOrderEventStubs::submitted(&order, account_id));
    let submitted_order = cached_order_or(&execution_engine, &order);
    execution_engine.process(&TestOrderEventStubs::accepted(
        &submitted_order,
        account_id,
        venue_order_id,
    ));

    let cache = execution_engine.cache().borrow();
    assert_eq!(
        cache.order(&order.client_order_id()).unwrap().status(),
        expected_status
    );
    assert!(cache.own_order_book(&instrument.id).is_none());
}

#[rstest]
fn test_failed_terminal_event_removes_order_from_own_book() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let config = ExecutionEngineConfig {
        manage_own_order_books: true,
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    let client_order_id = order.client_order_id();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    execution_engine.process(&TestOrderEventStubs::submitted(&order, account_id));
    let submitted_order = cached_order_or(&execution_engine, &order);
    execution_engine.process(&TestOrderEventStubs::accepted(
        &submitted_order,
        account_id,
        VenueOrderId::from("V-001"),
    ));
    assert!(
        execution_engine
            .cache()
            .borrow()
            .own_order_book(&instrument.id)
            .is_some_and(|own_book| own_book.is_order_in_book(&client_order_id))
    );

    // A mismatched strategy ID makes the cancel fail to apply
    let canceled = OrderEventAny::Canceled(build_order_canceled(
        order.trader_id(),
        StrategyId::from("S-OTHER"),
        instrument.id,
        client_order_id,
        Some(VenueOrderId::from("V-001")),
        Some(account_id),
    ));
    execution_engine.process(&canceled);

    let cache = execution_engine.cache().borrow();
    let own_book = cache.own_order_book(&instrument.id).unwrap();
    assert_eq!(
        cache.order(&client_order_id).unwrap().status(),
        OrderStatus::Accepted
    );
    assert!(cache.is_order_closed(&client_order_id));
    assert!(!cache.is_order_open(&client_order_id));
    assert!(own_book.bid_client_order_ids().is_empty());
    assert!(own_book.bids_as_map(None, None, None).is_empty());
}

#[rstest]
fn test_submit_order_adds_to_own_book_bid() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: true,
        snapshot_orders: true,
        snapshot_positions: true,
        manage_own_order_books: true, // Enable own order book management
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("10.0").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let cache = execution_engine.cache().borrow();
    let own_book = cache
        .try_own_order_book(&order.instrument_id())
        .expect("Own order book should exist");

    assert_eq!(
        own_book.update_count, 1,
        "Own order book should have update count of 1"
    );

    let asks = own_book.asks_as_map(None, None, None);
    assert_eq!(asks.len(), 0, "Own order book should have no ask orders");

    let bids = own_book.bids_as_map(None, None, None);
    assert_eq!(
        bids.len(),
        1,
        "Own order book should have exactly one bid price level"
    );

    let price_key = dec!(10.0);
    assert!(
        bids.contains_key(&price_key),
        "Own order book should contain bid orders at price 10.0"
    );

    let bid_orders = &bids[&price_key];
    assert_eq!(
        bid_orders.len(),
        1,
        "Should have exactly one order at price level 10.0"
    );

    let own_order = &bid_orders[0];
    assert_eq!(
        own_order.client_order_id,
        order.client_order_id(),
        "Own order should have the same client order ID"
    );
    assert_eq!(
        own_order.price.as_decimal(),
        dec!(10.0),
        "Own order should have price 10.0"
    );
    assert_eq!(
        own_order.size.as_decimal(),
        Decimal::from(100_000),
        "Own order should have size 100,000"
    );
    assert_eq!(
        own_order.status,
        OrderStatus::Initialized,
        "Own order should have status Initialized"
    );

    assert!(
        own_book.is_order_in_book(&order.client_order_id()),
        "Order should be in the own order book"
    );

    let bid_client_order_ids = own_book.bid_client_order_ids();
    assert_eq!(
        bid_client_order_ids.len(),
        1,
        "Should have exactly one bid client order ID"
    );
    assert_eq!(
        bid_client_order_ids[0],
        order.client_order_id(),
        "Bid client order ID should match the submitted order"
    );

    let ask_client_order_ids = own_book.ask_client_order_ids();
    assert_eq!(
        ask_client_order_ids.len(),
        0,
        "Should have no ask client order IDs"
    );
}

#[rstest]
fn test_submit_order_adds_to_own_book_ask() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: true,
        snapshot_orders: true,
        snapshot_positions: true,
        manage_own_order_books: true, // Enable own order book management
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("11.0").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let cache = execution_engine.cache().borrow();
    let own_book = cache
        .try_own_order_book(&order.instrument_id())
        .expect("Own order book should exist");

    assert_eq!(
        own_book.update_count, 1,
        "Own order book should have update count of 1"
    );

    let bids = own_book.bids_as_map(None, None, None);
    assert_eq!(bids.len(), 0, "Own order book should have no bid orders");

    let asks = own_book.asks_as_map(None, None, None);
    assert_eq!(
        asks.len(),
        1,
        "Own order book should have exactly one ask price level"
    );

    let price_key = dec!(11.0);
    assert!(
        asks.contains_key(&price_key),
        "Own order book should contain ask orders at price 11.0"
    );

    let ask_orders = &asks[&price_key];
    assert_eq!(
        ask_orders.len(),
        1,
        "Should have exactly one order at price level 11.0"
    );

    let own_order = &ask_orders[0];
    assert_eq!(
        own_order.client_order_id,
        order.client_order_id(),
        "Own order should have the same client order ID"
    );
    assert_eq!(
        own_order.price.as_decimal(),
        dec!(11.0),
        "Own order should have price 11.0"
    );
    assert_eq!(
        own_order.size.as_decimal(),
        Decimal::from(100_000),
        "Own order should have size 100,000"
    );
    assert_eq!(
        own_order.status,
        OrderStatus::Initialized,
        "Own order should have status Initialized"
    );

    assert!(
        own_book.is_order_in_book(&order.client_order_id()),
        "Order should be in the own order book"
    );

    let ask_client_order_ids = own_book.ask_client_order_ids();
    assert_eq!(
        ask_client_order_ids.len(),
        1,
        "Should have exactly one ask client order ID"
    );
    assert_eq!(
        ask_client_order_ids[0],
        order.client_order_id(),
        "Ask client order ID should match the submitted order"
    );

    let bid_client_order_ids = own_book.bid_client_order_ids();
    assert_eq!(
        bid_client_order_ids.len(),
        0,
        "Should have no bid client order IDs"
    );
}

#[rstest]
fn test_cancel_order_removes_from_own_book() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: true,
        snapshot_orders: true,
        snapshot_positions: true,
        manage_own_order_books: true, // Enable own order book management
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let order_bid = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("10.0").unwrap())
        .build();

    let order_ask = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-2"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("11.0").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order_bid.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order_ask.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let submit_order_bid = SubmitOrder::from_order(
        &order_bid,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    let submit_order_ask = SubmitOrder::from_order(
        &order_ask,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    // Submit orders to create own order books
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order_bid));
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order_ask));
    let order_submitted_bid = TestOrderEventStubs::submitted(&order_bid, account_id);
    let order_submitted_ask = TestOrderEventStubs::submitted(&order_ask, account_id);
    execution_engine.process(&order_submitted_bid);
    execution_engine.process(&order_submitted_ask);

    let order_accepted_bid =
        TestOrderEventStubs::accepted(&order_bid, account_id, VenueOrderId::from("V-001"));
    let order_accepted_ask =
        TestOrderEventStubs::accepted(&order_ask, account_id, VenueOrderId::from("V-002"));
    execution_engine.process(&order_accepted_bid);
    execution_engine.process(&order_accepted_ask);

    let cancel_order_bid = CancelOrder {
        trader_id,
        client_id: Some(ClientId::from("STUB")),
        strategy_id,
        instrument_id: instrument.id,
        client_order_id: order_bid.client_order_id(),
        venue_order_id: Some(VenueOrderId::from("V-001")),
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    let cancel_order_ask = CancelOrder {
        trader_id,
        client_id: Some(ClientId::from("STUB")),
        strategy_id,
        instrument_id: instrument.id,
        client_order_id: order_ask.client_order_id(),
        venue_order_id: Some(VenueOrderId::from("V-002")),
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::CancelOrder(cancel_order_bid));
    execution_engine.execute(TradingCommand::CancelOrder(cancel_order_ask));

    let order_canceled_bid =
        TestOrderEventStubs::canceled(&order_bid, account_id, Some(VenueOrderId::from("V-001")));
    let order_canceled_ask =
        TestOrderEventStubs::canceled(&order_ask, account_id, Some(VenueOrderId::from("V-002")));
    execution_engine.process(&order_canceled_bid);
    execution_engine.process(&order_canceled_ask);

    let cache = execution_engine.cache().borrow();
    let own_book = cache
        .try_own_order_book(&instrument.id)
        .expect("Own order book should exist");

    assert_eq!(own_book.update_count, 8, "Expected update count to be 8");

    let bid_client_order_ids = own_book.bid_client_order_ids();
    let ask_client_order_ids = own_book.ask_client_order_ids();

    assert!(bid_client_order_ids.is_empty(), "Expected no bid orders");
    assert!(ask_client_order_ids.is_empty(), "Expected no ask orders");

    let bids = own_book.bids_as_map(None, None, None);
    let asks = own_book.asks_as_map(None, None, None);

    assert!(bids.is_empty(), "Expected no bid orders in own book");
    assert!(asks.is_empty(), "Expected no ask orders in own book");
}

#[rstest]
fn test_own_book_status_filtering() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: true,
        snapshot_orders: true,
        snapshot_positions: true,
        manage_own_order_books: true, // Enable own order book management
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let order_bid = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("10.0").unwrap())
        .build();

    let order_ask = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-2"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("11.0").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order_bid.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order_ask.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let submit_order_bid = SubmitOrder::from_order(
        &order_bid,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    let submit_order_ask = SubmitOrder::from_order(
        &order_ask,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    // Submit orders to create own order books
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order_bid));
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order_ask));
    let order_submitted_bid = TestOrderEventStubs::submitted(&order_bid, account_id);
    let order_submitted_ask = TestOrderEventStubs::submitted(&order_ask, account_id);
    execution_engine.process(&order_submitted_bid);
    execution_engine.process(&order_submitted_ask);

    let order_accepted_bid =
        TestOrderEventStubs::accepted(&order_bid, account_id, VenueOrderId::from("V-001"));
    let order_accepted_ask =
        TestOrderEventStubs::accepted(&order_ask, account_id, VenueOrderId::from("V-002"));
    execution_engine.process(&order_accepted_bid);
    execution_engine.process(&order_accepted_ask);

    let accepted_statuses: AHashSet<OrderStatus> =
        AHashSet::from_iter([OrderStatus::Accepted, OrderStatus::PartiallyFilled]);
    {
        let cache = execution_engine.cache().borrow();
        let own_book = cache.try_own_order_book(&instrument.id).unwrap();
        let filtered_bids = own_book.bids_as_map(Some(&accepted_statuses), None, None);
        let filtered_asks = own_book.asks_as_map(Some(&accepted_statuses), None, None);
        assert_eq!(filtered_bids.len(), 1);
        assert_eq!(filtered_asks.len(), 1);
        assert_eq!(filtered_bids[&dec!(10.0)].len(), 1);
        assert_eq!(filtered_asks[&dec!(11.0)].len(), 1);
        assert_eq!(
            filtered_bids[&dec!(10.0)][0].client_order_id,
            order_bid.client_order_id(),
        );
        assert_eq!(
            filtered_asks[&dec!(11.0)][0].client_order_id,
            order_ask.client_order_id(),
        );
    }

    let cancel_order_bid = CancelOrder {
        trader_id,
        client_id: Some(ClientId::from("STUB")),
        strategy_id,
        instrument_id: instrument.id,
        client_order_id: order_bid.client_order_id(),
        venue_order_id: Some(VenueOrderId::from("V-001")),
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    let cancel_order_ask = CancelOrder {
        trader_id,
        client_id: Some(ClientId::from("STUB")),
        strategy_id,
        instrument_id: instrument.id,
        client_order_id: order_ask.client_order_id(),
        venue_order_id: Some(VenueOrderId::from("V-002")),
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::CancelOrder(cancel_order_bid));
    execution_engine.execute(TradingCommand::CancelOrder(cancel_order_ask));

    let order_canceled_bid =
        TestOrderEventStubs::canceled(&order_bid, account_id, Some(VenueOrderId::from("V-001")));
    let order_canceled_ask =
        TestOrderEventStubs::canceled(&order_ask, account_id, Some(VenueOrderId::from("V-002")));
    execution_engine.process(&order_canceled_bid);
    execution_engine.process(&order_canceled_ask);

    let cache = execution_engine.cache().borrow();

    // First check that the orders in the cache have been updated to Canceled status
    let bid_order = cache
        .order(&order_bid.client_order_id())
        .expect("Bid order should exist in cache");
    let ask_order = cache
        .order(&order_ask.client_order_id())
        .expect("Ask order should exist in cache");

    assert_eq!(
        bid_order.status(),
        OrderStatus::Canceled,
        "Bid order should be in Canceled status"
    );
    assert_eq!(
        ask_order.status(),
        OrderStatus::Canceled,
        "Ask order should be in Canceled status"
    );

    let own_book = cache
        .try_own_order_book(&instrument.id)
        .expect("Own order book should exist");

    assert_eq!(own_book.update_count, 8, "Expected update count to be 8");
    let bids = own_book.bids_as_map(None, None, None);
    let asks = own_book.asks_as_map(None, None, None);

    assert_eq!(
        bids.len(),
        0,
        "Expected 0 bid orders in own book after cancellation"
    );
    assert_eq!(
        asks.len(),
        0,
        "Expected 0 ask orders in own book after cancellation"
    );

    // Since orders are removed from the own book when canceled,
    // filtering by any status should return empty results
    let filtered_bids = own_book.bids_as_map(Some(&accepted_statuses), None, None);
    let filtered_asks = own_book.asks_as_map(Some(&accepted_statuses), None, None);

    assert!(
        filtered_bids.is_empty(),
        "Expected no bid orders after cancellation"
    );
    assert!(
        filtered_asks.is_empty(),
        "Expected no ask orders after cancellation"
    );
}

#[rstest]
fn test_filled_order_removes_from_own_book() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: true,
        snapshot_orders: true,
        snapshot_positions: true,
        manage_own_order_books: true, // Enable own order book management
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let order_bid = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("10.0").unwrap())
        .build();

    let order_ask = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-2"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("11.0").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order_bid.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order_ask.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let submit_order_bid = SubmitOrder::from_order(
        &order_bid,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    let submit_order_ask = SubmitOrder::from_order(
        &order_ask,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    // Submit orders to create own order books
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order_bid));
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order_ask));
    let order_submitted_bid = TestOrderEventStubs::submitted(&order_bid, account_id);
    let order_submitted_ask = TestOrderEventStubs::submitted(&order_ask, account_id);
    execution_engine.process(&order_submitted_bid);
    execution_engine.process(&order_submitted_ask);

    let order_accepted_bid =
        TestOrderEventStubs::accepted(&order_bid, account_id, VenueOrderId::from("V-001"));
    let order_accepted_ask =
        TestOrderEventStubs::accepted(&order_ask, account_id, VenueOrderId::from("V-002"));
    execution_engine.process(&order_accepted_bid);
    execution_engine.process(&order_accepted_ask);
    let order_filled_bid = OrderEventAny::Filled(build_order_filled(
        order_bid.trader_id(),
        order_bid.strategy_id(),
        instrument.id(),
        order_bid.client_order_id(),
        VenueOrderId::from("V-001"), // Use the same venue_order_id as the accepted event
        account_id,
        TradeId::new("E-19700101-000000-001-001"),
        order_bid.order_side(),
        order_bid.order_type(),
        order_bid.quantity(), // last_qty: set to full order quantity to ensure Filled status
        Price::from_str("10.0").unwrap(), // last_px
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None, // position_id
        None, // commission
    ));
    let order_filled_ask = OrderEventAny::Filled(build_order_filled(
        order_ask.trader_id(),
        order_ask.strategy_id(),
        instrument.id(),
        order_ask.client_order_id(),
        VenueOrderId::from("V-002"), // Use the same venue_order_id as the accepted event
        account_id,
        TradeId::new("E-19700101-000000-001-002"),
        order_ask.order_side(),
        order_ask.order_type(),
        order_ask.quantity(), // last_qty: set to full order quantity to ensure Filled status
        Price::from_str("11.0").unwrap(), // last_px
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None, // position_id
        None, // commission
    ));
    execution_engine.process(&order_filled_bid);
    execution_engine.process(&order_filled_ask);

    let cache = execution_engine.cache().borrow();

    let bid_order = cache
        .order(&order_bid.client_order_id())
        .expect("Bid order should exist in cache");
    let ask_order = cache
        .order(&order_ask.client_order_id())
        .expect("Ask order should exist in cache");

    assert_eq!(
        bid_order.status(),
        OrderStatus::Filled,
        "Bid order should be in Filled status"
    );
    assert_eq!(
        ask_order.status(),
        OrderStatus::Filled,
        "Ask order should be in Filled status"
    );

    let own_book = cache
        .try_own_order_book(&instrument.id)
        .expect("Own order book should exist");

    assert_eq!(own_book.update_count, 8, "Expected update count to be 8");
    let bids = own_book.bids_as_map(None, None, None);
    let asks = own_book.asks_as_map(None, None, None);

    assert_eq!(
        bids.len(),
        0,
        "Expected 0 bid orders in own book after fill"
    );
    assert_eq!(
        asks.len(),
        0,
        "Expected 0 ask orders in own book after fill"
    );

    let bids = own_book.bids_as_map(None, None, None);
    let asks = own_book.asks_as_map(None, None, None);

    assert!(bids.is_empty(), "Expected no bid orders after fill");
    assert!(asks.is_empty(), "Expected no ask orders after fill");
}

#[rstest]
fn test_partially_filled_order_shrinks_own_book_quantity() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: true,
        snapshot_orders: true,
        snapshot_positions: true,
        manage_own_order_books: true,
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let order_bid = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("10.0").unwrap())
        .build();

    let order_ask = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-2"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("11.0").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order_bid.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order_ask.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let submit_order_bid = SubmitOrder::from_order(
        &order_bid,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    let submit_order_ask = SubmitOrder::from_order(
        &order_ask,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order_bid));
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order_ask));
    let order_submitted_bid = TestOrderEventStubs::submitted(&order_bid, account_id);
    let order_submitted_ask = TestOrderEventStubs::submitted(&order_ask, account_id);
    execution_engine.process(&order_submitted_bid);
    execution_engine.process(&order_submitted_ask);

    let order_accepted_bid =
        TestOrderEventStubs::accepted(&order_bid, account_id, VenueOrderId::from("V-001"));
    let order_accepted_ask =
        TestOrderEventStubs::accepted(&order_ask, account_id, VenueOrderId::from("V-002"));
    execution_engine.process(&order_accepted_bid);
    execution_engine.process(&order_accepted_ask);

    {
        let cache = execution_engine.cache().borrow();
        let own_book = cache
            .try_own_order_book(&instrument.id)
            .expect("Own order book should exist");
        let bid_quantities = own_book.bid_quantity(None, None, None, None, None);
        let ask_quantities = own_book.ask_quantity(None, None, None, None, None);

        assert_eq!(bid_quantities.get(&dec!(10.0)), Some(&dec!(100_000)));
        assert_eq!(ask_quantities.get(&dec!(11.0)), Some(&dec!(100_000)));
    }

    let order_filled_bid = OrderEventAny::Filled(build_order_filled(
        order_bid.trader_id(),
        order_bid.strategy_id(),
        instrument.id(),
        order_bid.client_order_id(),
        VenueOrderId::from("V-001"),
        account_id,
        TradeId::new("E-19700101-000000-001-001"),
        order_bid.order_side(),
        order_bid.order_type(),
        Quantity::from(40_000), // last_qty: partial fill
        Price::from_str("10.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None, // position_id
        None, // commission
    ));
    let order_filled_ask = OrderEventAny::Filled(build_order_filled(
        order_ask.trader_id(),
        order_ask.strategy_id(),
        instrument.id(),
        order_ask.client_order_id(),
        VenueOrderId::from("V-002"),
        account_id,
        TradeId::new("E-19700101-000000-001-002"),
        order_ask.order_side(),
        order_ask.order_type(),
        Quantity::from(40_000), // last_qty: partial fill
        Price::from_str("11.0").unwrap(),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None, // position_id
        None, // commission
    ));
    execution_engine.process(&order_filled_bid);
    execution_engine.process(&order_filled_ask);

    let cache = execution_engine.cache().borrow();

    let bid_order = cache
        .order(&order_bid.client_order_id())
        .expect("Bid order should exist in cache");
    let ask_order = cache
        .order(&order_ask.client_order_id())
        .expect("Ask order should exist in cache");

    let own_book = cache
        .try_own_order_book(&instrument.id)
        .expect("Own order book should exist");

    let bid_quantities = own_book.bid_quantity(None, None, None, None, None);
    let ask_quantities = own_book.ask_quantity(None, None, None, None, None);

    assert_eq!(bid_order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(ask_order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(bid_order.leaves_qty(), Quantity::from(60_000));
    assert_eq!(ask_order.leaves_qty(), Quantity::from(60_000));
    assert_eq!(bid_quantities.get(&dec!(10.0)), Some(&dec!(60_000)));
    assert_eq!(ask_quantities.get(&dec!(11.0)), Some(&dec!(60_000)));
}

#[rstest]
fn test_order_updates_in_own_book() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: true,
        snapshot_orders: true,
        snapshot_positions: true,
        manage_own_order_books: true, // Enable own order book management
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let order_bid = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("10.0").unwrap())
        .build();

    let order_ask = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-2"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("11.0").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order_bid.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order_ask.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let submit_order_bid = SubmitOrder::from_order(
        &order_bid,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    let submit_order_ask = SubmitOrder::from_order(
        &order_ask,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    // Submit orders to create own order books
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order_bid));
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order_ask));
    let order_submitted_bid = TestOrderEventStubs::submitted(&order_bid, account_id);
    let order_submitted_ask = TestOrderEventStubs::submitted(&order_ask, account_id);
    execution_engine.process(&order_submitted_bid);
    execution_engine.process(&order_submitted_ask);

    let order_accepted_bid =
        TestOrderEventStubs::accepted(&order_bid, account_id, VenueOrderId::from("V-001"));
    let order_accepted_ask =
        TestOrderEventStubs::accepted(&order_ask, account_id, VenueOrderId::from("V-002"));
    execution_engine.process(&order_accepted_bid);
    execution_engine.process(&order_accepted_ask);

    let new_bid_price = Price::from_str("9.0").unwrap();
    let new_ask_price = Price::from_str("12.0").unwrap();

    let order_updated_bid = OrderEventAny::Updated(build_order_updated(
        order_bid.trader_id(),
        order_bid.strategy_id(),
        instrument.id(),
        order_bid.client_order_id(),
        order_bid.quantity(),
        Some(VenueOrderId::from("V-001")), // venue_order_id
        Some(account_id),                  // account_id
        Some(new_bid_price),               // new price
        None,                              // trigger_price
        None,                              // protection_price
        false,                             // is_quote_quantity
    ));

    let order_updated_ask = OrderEventAny::Updated(build_order_updated(
        order_ask.trader_id(),
        order_ask.strategy_id(),
        instrument.id(),
        order_ask.client_order_id(),
        order_ask.quantity(),
        Some(VenueOrderId::from("V-002")), // venue_order_id
        Some(account_id),                  // account_id
        Some(new_ask_price),               // new price
        None,                              // trigger_price
        None,                              // protection_price
        false,                             // is_quote_quantity
    ));

    execution_engine.process(&order_updated_bid);
    execution_engine.process(&order_updated_ask);

    let cache = execution_engine.cache().borrow();
    let own_book = cache
        .try_own_order_book(&instrument.id)
        .expect("Own order book should exist");

    assert_eq!(own_book.update_count, 8, "Expected update count to be 8");
    let bids = own_book.bids_as_map(None, None, None);
    let asks = own_book.asks_as_map(None, None, None);

    assert_eq!(bids.len(), 1, "Expected 1 bid order in own book");
    assert_eq!(asks.len(), 1, "Expected 1 ask order in own book");

    let bid_orders = bids
        .get(&new_bid_price.as_decimal())
        .expect("Should have bid orders at new price");
    assert_eq!(
        bid_orders.len(),
        1,
        "Should have exactly 1 bid order at new price"
    );
    let own_order_bid = &bid_orders[0];
    assert_eq!(own_order_bid.client_order_id, order_bid.client_order_id());
    assert_eq!(own_order_bid.price, new_bid_price);
    assert_eq!(own_order_bid.status, OrderStatus::Accepted);

    let ask_orders = asks
        .get(&new_ask_price.as_decimal())
        .expect("Should have ask orders at new price");
    assert_eq!(
        ask_orders.len(),
        1,
        "Should have exactly 1 ask order at new price"
    );
    let own_order_ask = &ask_orders[0];
    assert_eq!(own_order_ask.client_order_id, order_ask.client_order_id());
    assert_eq!(own_order_ask.price, new_ask_price);
    assert_eq!(own_order_ask.status, OrderStatus::Accepted);
    let accepted_statuses: AHashSet<OrderStatus> = AHashSet::from_iter([OrderStatus::Accepted]);

    let filtered_bids = own_book.bids_as_map(Some(&accepted_statuses), None, None);
    let filtered_asks = own_book.asks_as_map(Some(&accepted_statuses), None, None);

    assert_eq!(
        filtered_bids.len(),
        1,
        "Should have 1 bid order with ACCEPTED status"
    );
    assert_eq!(
        filtered_asks.len(),
        1,
        "Should have 1 ask order with ACCEPTED status"
    );

    let filtered_bid_orders = filtered_bids
        .get(&new_bid_price.as_decimal())
        .expect("Should have filtered bid orders");
    let filtered_ask_orders = filtered_asks
        .get(&new_ask_price.as_decimal())
        .expect("Should have filtered ask orders");

    assert_eq!(
        filtered_bid_orders.len(),
        1,
        "Should have exactly 1 filtered bid order"
    );
    assert_eq!(
        filtered_ask_orders.len(),
        1,
        "Should have exactly 1 filtered ask order"
    );

    assert_eq!(
        filtered_bid_orders[0].client_order_id,
        order_bid.client_order_id()
    );
    assert_eq!(
        filtered_ask_orders[0].client_order_id,
        order_ask.client_order_id()
    );
}

#[rstest]
fn test_position_flip_with_own_order_book() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: true,
        snapshot_orders: true,
        snapshot_positions: true,
        manage_own_order_books: true, // Enable own order book management
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let buy_order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("1.0").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(buy_order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let submit_buy_order = SubmitOrder::from_order(
        &buy_order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    // Submit buy order to create own order book
    execution_engine.execute(TradingCommand::SubmitOrder(submit_buy_order));

    let order_submitted_buy = TestOrderEventStubs::submitted(&buy_order, account_id);
    let order_accepted_buy =
        TestOrderEventStubs::accepted(&buy_order, account_id, VenueOrderId::from("V-001"));
    execution_engine.process(&order_submitted_buy);
    execution_engine.process(&order_accepted_buy);

    let order_filled_buy = OrderEventAny::Filled(build_order_filled(
        buy_order.trader_id(),
        buy_order.strategy_id(),
        instrument.id(),
        buy_order.client_order_id(),
        VenueOrderId::from("V-001"),
        account_id,
        TradeId::new("E-19700101-000000-001-001"),
        buy_order.order_side(),
        buy_order.order_type(),
        buy_order.quantity(), // last_qty: set to full order quantity to ensure Filled status
        Price::from_str("1.0").unwrap(), // last_px
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None, // position_id
        None, // commission
    ));
    execution_engine.process(&order_filled_buy);

    // The position ID should be generated by the execution engine
    // Let's find the position that was created
    let position_id = {
        let cache = execution_engine.cache().borrow();
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(
            positions.len(),
            1,
            "Should have exactly 1 position after buy order fill"
        );

        let original_position = &positions[0];

        assert!(
            original_position.is_open(),
            "Original position should be open"
        );
        assert_eq!(
            original_position.side,
            PositionSide::Long,
            "Original position should be long"
        );
        assert_eq!(
            original_position.quantity,
            Quantity::from(100_000),
            "Original position should have correct quantity"
        );

        original_position.id
    };

    let sell_order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-2"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(200_000)) // Twice the size to flip position
        .price(Price::from_str("1.1").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(sell_order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let submit_sell_order = SubmitOrder {
        trader_id,
        strategy_id,
        instrument_id: instrument.id,
        client_order_id: sell_order.client_order_id(),
        order_init: sell_order.init_event().clone(),
        position_id: Some(position_id),
        params: None,
        client_id: Some(ClientId::from("STUB")),
        exec_algorithm_id: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::SubmitOrder(submit_sell_order));

    let order_submitted_sell = TestOrderEventStubs::submitted(&sell_order, account_id);
    let order_accepted_sell =
        TestOrderEventStubs::accepted(&sell_order, account_id, VenueOrderId::from("V-002"));
    execution_engine.process(&order_submitted_sell);
    execution_engine.process(&order_accepted_sell);

    let order_filled_sell = OrderEventAny::Filled(build_order_filled(
        sell_order.trader_id(),
        sell_order.strategy_id(),
        instrument.id(),
        sell_order.client_order_id(),
        VenueOrderId::from("V-002"),
        account_id,
        TradeId::new("E-19700101-000000-001-002"),
        sell_order.order_side(),
        sell_order.order_type(),
        sell_order.quantity(), // last_qty: set to full order quantity to ensure Filled status
        Price::from_str("1.1").unwrap(), // last_px
        instrument.quote_currency(),
        LiquiditySide::Maker,
        Some(position_id), // position_id
        None,              // commission
    ));
    execution_engine.process(&order_filled_sell);

    let cache = execution_engine.cache().borrow();

    let positions = cache.positions(None, None, None, None, None);
    assert_eq!(
        positions.len(),
        1,
        "Expected 1 position after position flip (position replacement)"
    );

    // Get the flipped position
    let flipped_position = &positions[0];

    assert!(
        flipped_position.is_open(),
        "Flipped position should be open"
    );
    assert_eq!(
        flipped_position.side,
        PositionSide::Short,
        "Flipped position should be short"
    );
    assert_eq!(
        flipped_position.quantity,
        Quantity::from(100_000),
        "Flipped position should have correct quantity"
    );

    // The position ID remains the same but the side and quantity have changed
    assert_eq!(
        flipped_position.id, position_id,
        "Position ID should remain the same after flip"
    );

    let own_book = cache
        .try_own_order_book(&instrument.id)
        .expect("Own order book should exist");
    assert!(
        own_book.update_count > 0,
        "Own order book should have been updated"
    );

    // Orders should be removed from own book after fill
    let bids = own_book.bids_as_map(None, None, None);
    let asks = own_book.asks_as_map(None, None, None);

    assert_eq!(
        bids.len(),
        0,
        "Expected 0 bid orders in own book after fill"
    );
    assert_eq!(asks.len(), 0, "Expected 0 ask orders after fill");
}

#[rstest]
fn test_own_book_with_crossed_orders() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: true,
        snapshot_orders: true,
        snapshot_positions: true,
        manage_own_order_books: true, // Enable own order book management
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let buy_order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("1.05").unwrap()) // Buy at 1.05
        .build();

    let sell_order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-2"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("1.04").unwrap()) // Sell at 1.04 (below the bid)
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(buy_order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(sell_order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let submit_buy_order = SubmitOrder::from_order(
        &buy_order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    let submit_sell_order = SubmitOrder::from_order(
        &sell_order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    // Submit orders to create own order books
    execution_engine.execute(TradingCommand::SubmitOrder(submit_buy_order));
    execution_engine.execute(TradingCommand::SubmitOrder(submit_sell_order));
    let order_submitted_buy = TestOrderEventStubs::submitted(&buy_order, account_id);
    let order_submitted_sell = TestOrderEventStubs::submitted(&sell_order, account_id);
    execution_engine.process(&order_submitted_buy);
    execution_engine.process(&order_submitted_sell);

    let order_accepted_buy =
        TestOrderEventStubs::accepted(&buy_order, account_id, VenueOrderId::from("V-001"));
    let order_accepted_sell =
        TestOrderEventStubs::accepted(&sell_order, account_id, VenueOrderId::from("V-002"));
    execution_engine.process(&order_accepted_buy);
    execution_engine.process(&order_accepted_sell);

    let cache = execution_engine.cache().borrow();
    let own_book = cache
        .try_own_order_book(&instrument.id)
        .expect("Own order book should exist");

    assert!(
        own_book.update_count > 0,
        "Expected update count to be greater than 0"
    );

    let bids = own_book.bids_as_map(None, None, None);
    let asks = own_book.asks_as_map(None, None, None);

    assert_eq!(bids.len(), 1, "Expected 1 bid order in own book");
    assert_eq!(asks.len(), 1, "Expected 1 ask order in own book");

    let bid_price = dec!(1.05);
    let ask_price = dec!(1.04);

    assert!(
        bids.contains_key(&bid_price),
        "Expected bid order at price 1.05"
    );
    assert!(
        asks.contains_key(&ask_price),
        "Expected ask order at price 1.04"
    );

    // The own book doesn't enforce market integrity rules like not allowing crossed books
    // because it's just tracking the orders, not matching them
    let accepted_statuses: AHashSet<OrderStatus> = AHashSet::from_iter([OrderStatus::Accepted]);

    let active_bid_orders = own_book.bids_as_map(Some(&accepted_statuses), None, None);
    let active_ask_orders = own_book.asks_as_map(Some(&accepted_statuses), None, None);

    assert_eq!(active_bid_orders.len(), 1, "Expected 1 active bid order");
    assert!(
        active_bid_orders.contains_key(&bid_price),
        "Expected active bid order at price 1.05"
    );

    assert_eq!(active_ask_orders.len(), 1, "Expected 1 active ask order");
    assert!(
        active_ask_orders.contains_key(&ask_price),
        "Expected active ask order at price 1.04"
    );
}

#[rstest]
fn test_own_book_with_contingent_orders() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: false,
        snapshot_orders: false,
        snapshot_positions: false,
        manage_own_order_books: true, // Enable own order book management
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let entry_order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("1.00").unwrap()) // Limit entry price
        .build();

    let tp_order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-002-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("1.10").unwrap()) // Take profit at 1.10
        .build();

    let sl_order = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-003-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from_str("0.90").unwrap()) // Stop loss trigger at 0.90
        .build();
    let submit_entry_order = SubmitOrder::from_order(
        &entry_order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    let submit_tp_order = SubmitOrder::from_order(
        &tp_order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    let submit_sl_order = SubmitOrder::from_order(
        &sl_order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            entry_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(tp_order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(sl_order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine.execute(TradingCommand::SubmitOrder(submit_entry_order));

    // Submit TP order (in a real bracket, this would be contingent but for testing we submit it)
    execution_engine.execute(TradingCommand::SubmitOrder(submit_tp_order));

    let entry_submitted_event = TestOrderEventStubs::submitted(&entry_order, account_id);
    execution_engine.process(&entry_submitted_event);

    let entry_accepted_event =
        TestOrderEventStubs::accepted(&entry_order, account_id, VenueOrderId::from("1"));
    execution_engine.process(&entry_accepted_event);

    let tp_submitted_event = TestOrderEventStubs::submitted(&tp_order, account_id);
    execution_engine.process(&tp_submitted_event);

    let tp_accepted_event =
        TestOrderEventStubs::accepted(&tp_order, account_id, VenueOrderId::from("2"));
    execution_engine.process(&tp_accepted_event);

    let cache = execution_engine.cache().borrow();
    let own_book = cache
        .try_own_order_book(&instrument.id)
        .expect("Own order book should exist");
    assert!(
        own_book.update_count > 1,
        "Own order book should have been updated"
    );

    // Entry order should be in the book as a bid
    let bids = own_book.bids_as_map(None, None, None);
    assert_eq!(bids.len(), 1, "Expected 1 bid order in own book");
    let bid_price = dec!(1.00);
    assert!(bids.contains_key(&bid_price), "Expected bid at price 1.00");
    assert_eq!(
        bids[&bid_price].len(),
        1,
        "Expected 1 order at bid price 1.00"
    );

    // TP order should be in the book as an ask (submitted)
    let asks = own_book.asks_as_map(None, None, None);
    assert_eq!(asks.len(), 1, "Expected 1 ask order in own book");
    let ask_price = dec!(1.10);
    assert!(asks.contains_key(&ask_price), "Expected ask at price 1.10");
    assert_eq!(
        asks[&ask_price].len(),
        1,
        "Expected 1 order at ask price 1.10"
    );

    drop(cache); // Release the borrow before processing more events

    // Now fill the entry order - get the updated order from cache to ensure venue_order_id is set
    let cached_entry_order = {
        let cache = execution_engine.cache().borrow();
        cache
            .order(&entry_order.client_order_id())
            .expect("Entry order should exist in cache")
            .clone()
    };

    let entry_filled_event = TestOrderEventStubs::filled(
        &cached_entry_order,
        &InstrumentAny::CurrencyPair(instrument.clone()),
        None, // trade_id
        None, // position_id
        None, // last_px
        None, // last_qty
        None, // liquidity_side
        None, // commission
        None, // ts_filled_ns
        None, // account_id
    );
    execution_engine.process(&entry_filled_event);

    // Submit and process SL order after entry is filled
    execution_engine.execute(TradingCommand::SubmitOrder(submit_sl_order));

    let sl_submitted_event = TestOrderEventStubs::submitted(&sl_order, account_id);
    execution_engine.process(&sl_submitted_event);

    let sl_accepted_event =
        TestOrderEventStubs::accepted(&sl_order, account_id, VenueOrderId::from("3"));
    execution_engine.process(&sl_accepted_event);

    let cache = execution_engine.cache().borrow();
    let own_book = cache
        .try_own_order_book(&instrument.id)
        .expect("Own order book should exist");

    // Entry order should be removed from the book as it's filled
    let bids = own_book.bids_as_map(None, None, None);
    assert_eq!(
        bids.len(),
        0,
        "Expected 0 bid orders in own book after entry fill"
    );

    // TP should still be in the book
    let asks = own_book.asks_as_map(None, None, None);
    assert_eq!(asks.len(), 1, "Expected 1 ask order in own book");
    let tp_price = dec!(1.10);
    assert!(
        asks.contains_key(&tp_price),
        "Expected TP order at price 1.10"
    );

    // Test that contingent orders are linked to the same position
    // Note: In this test setup, position IDs may not be automatically created
    // The main purpose is to test own order book functionality
    let entry_position_id = cache.position_id(&entry_order.client_order_id());
    let tp_position_id = cache.position_id(&tp_order.client_order_id());
    let sl_position_id = cache.position_id(&sl_order.client_order_id());

    // If position IDs exist, they should be the same for all orders in the bracket
    if let (Some(entry_pos_id), Some(tp_pos_id), Some(sl_pos_id)) =
        (entry_position_id, tp_position_id, sl_position_id)
    {
        assert_eq!(
            entry_pos_id, tp_pos_id,
            "TP order should have same position ID as entry order"
        );
        assert_eq!(
            entry_pos_id, sl_pos_id,
            "SL order should have same position ID as entry order"
        );
    }

    // The key test is that own order book behaves correctly regardless of position linking
}

#[rstest]
#[case(OrderStatus::Initialized, "1.00", vec![], true)]
#[case(OrderStatus::Submitted, "1.01", vec![OrderStatus::Submitted], true)]
#[case(OrderStatus::Accepted, "1.02", vec![OrderStatus::Submitted, OrderStatus::Accepted], true)]
#[case(OrderStatus::PartiallyFilled, "1.03", vec![OrderStatus::Submitted, OrderStatus::Accepted, OrderStatus::PartiallyFilled], true)]
#[case(OrderStatus::Filled, "1.04", vec![OrderStatus::Submitted, OrderStatus::Accepted, OrderStatus::Filled], false)]
#[case(OrderStatus::Canceled, "1.05", vec![OrderStatus::Submitted, OrderStatus::Accepted, OrderStatus::Canceled], false)]
fn test_own_book_order_status_filtering_parameterized(
    #[case] final_status: OrderStatus,
    #[case] price_str: &str,
    #[case] process_steps: Vec<OrderStatus>,
    #[case] expected_in_book: bool,
) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: false,
        snapshot_orders: false,
        snapshot_positions: false,
        manage_own_order_books: true, // Enable own order book management
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str(price_str).unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    // Submit the order
    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    for step in process_steps {
        match step {
            OrderStatus::Submitted => {
                let event = TestOrderEventStubs::submitted(&order, account_id);
                execution_engine.process(&event);
            }
            OrderStatus::Accepted => {
                let event =
                    TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("1"));
                execution_engine.process(&event);
            }
            OrderStatus::PartiallyFilled => {
                // Get the updated order from cache to ensure venue_order_id is set
                let cached_order = {
                    let cache = execution_engine.cache().borrow();
                    cache
                        .order(&order.client_order_id())
                        .expect("Order should exist in cache")
                        .clone()
                };

                let event = TestOrderEventStubs::filled(
                    &cached_order,
                    &InstrumentAny::CurrencyPair(instrument.clone()),
                    None,                         // trade_id
                    None,                         // position_id
                    None,                         // last_px
                    Some(Quantity::from(50_000)), // last_qty - partial fill
                    None,                         // liquidity_side
                    None,                         // commission
                    None,                         // ts_filled_ns
                    None,                         // account_id
                );
                execution_engine.process(&event);
            }
            OrderStatus::Filled => {
                // Get the updated order from cache to ensure venue_order_id is set
                let cached_order = {
                    let cache = execution_engine.cache().borrow();
                    cache
                        .order(&order.client_order_id())
                        .expect("Order should exist in cache")
                        .clone()
                };

                let event = TestOrderEventStubs::filled(
                    &cached_order,
                    &InstrumentAny::CurrencyPair(instrument.clone()),
                    None, // trade_id
                    None, // position_id
                    None, // last_px
                    None, // last_qty - full fill
                    None, // liquidity_side
                    None, // commission
                    None, // ts_filled_ns
                    None, // account_id
                );
                execution_engine.process(&event);
            }
            OrderStatus::Canceled => {
                let event = TestOrderEventStubs::canceled(
                    &order,
                    account_id,
                    Some(VenueOrderId::from("1")),
                );
                execution_engine.process(&event);
            }
            _ => {} // Handle other statuses if needed
        }
    }

    let cache = execution_engine.cache().borrow();
    let own_book = cache
        .try_own_order_book(&instrument.id)
        .expect("Own order book should exist");
    let price_decimal = Decimal::from_str(price_str).unwrap();

    if expected_in_book {
        let bids = own_book.bids_as_map(None, None, None);
        assert!(!bids.is_empty(), "Expected orders in own book");
        assert!(
            bids.contains_key(&price_decimal),
            "Expected order at price {price_str}"
        );

        // Test status filtering
        let status_filter: AHashSet<OrderStatus> = AHashSet::from_iter([final_status]);
        let filtered_bids = own_book.bids_as_map(Some(&status_filter), None, None);
        assert!(
            filtered_bids.contains_key(&price_decimal),
            "Expected order at price {price_str} with status {final_status:?}"
        );
    } else {
        // If we expect the order not to be in the book, check that the price level doesn't exist
        // or that it doesn't contain our order
        let bids = own_book.bids_as_map(None, None, None);
        if bids.contains_key(&price_decimal) {
            assert_eq!(
                bids[&price_decimal].len(),
                0,
                "Expected no orders at price {} after status {}",
                price_str,
                final_status as u8
            );
        }
    }
}

#[rstest]
fn test_own_book_combined_status_filtering() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: false,
        snapshot_orders: false,
        snapshot_positions: false,
        manage_own_order_books: true, // Enable own order book management
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let initialized_order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("1.00").unwrap())
        .build();

    let submitted_order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-002-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("1.01").unwrap())
        .build();

    let accepted_order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-003-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("1.02").unwrap())
        .build();

    let partially_filled_order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-004-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from_str("1.03").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            initialized_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            submitted_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            accepted_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            partially_filled_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();

    // 1. Submit initialized_order (remains INITIALIZED)
    let submit_initialized = SubmitOrder::from_order(
        &initialized_order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    execution_engine.execute(TradingCommand::SubmitOrder(submit_initialized));

    // 2. Submit and process submitted_order (becomes SUBMITTED)
    let submit_submitted = SubmitOrder::from_order(
        &submitted_order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    execution_engine.execute(TradingCommand::SubmitOrder(submit_submitted));
    let submitted_event = TestOrderEventStubs::submitted(&submitted_order, account_id);
    execution_engine.process(&submitted_event);

    // 3. Submit, submit, and accept accepted_order (becomes ACCEPTED)
    let submit_accepted = SubmitOrder::from_order(
        &accepted_order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    execution_engine.execute(TradingCommand::SubmitOrder(submit_accepted));
    let accepted_submitted_event = TestOrderEventStubs::submitted(&accepted_order, account_id);
    execution_engine.process(&accepted_submitted_event);
    let accepted_accepted_event =
        TestOrderEventStubs::accepted(&accepted_order, account_id, VenueOrderId::from("V-003"));
    execution_engine.process(&accepted_accepted_event);

    // 4. Submit, submit, accept, and partially fill partially_filled_order (becomes PARTIALLY_FILLED)
    let submit_partial = SubmitOrder::from_order(
        &partially_filled_order,
        trader_id,
        Some(ClientId::from("STUB")),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );
    execution_engine.execute(TradingCommand::SubmitOrder(submit_partial));
    let partial_submitted_event =
        TestOrderEventStubs::submitted(&partially_filled_order, account_id);
    execution_engine.process(&partial_submitted_event);
    let partial_accepted_event = TestOrderEventStubs::accepted(
        &partially_filled_order,
        account_id,
        VenueOrderId::from("V-004"),
    );
    execution_engine.process(&partial_accepted_event);

    // Get updated order from cache for partial fill
    let cached_partial_order = {
        let cache = execution_engine.cache().borrow();
        cache
            .order(&partially_filled_order.client_order_id())
            .expect("Order should exist in cache")
            .clone()
    };

    let partial_filled_event = TestOrderEventStubs::filled(
        &cached_partial_order,
        &InstrumentAny::CurrencyPair(instrument.clone()),
        None,                         // trade_id
        None,                         // position_id
        None,                         // last_px
        Some(Quantity::from(50_000)), // last_qty - partial fill
        None,                         // liquidity_side
        None,                         // commission
        None,                         // ts_filled_ns
        None,                         // account_id
    );
    execution_engine.process(&partial_filled_event);

    let cache = execution_engine.cache().borrow();
    let own_book = cache
        .try_own_order_book(&instrument.id)
        .expect("Own order book should exist");

    // INITIALIZED + SUBMITTED
    let early_statuses: AHashSet<OrderStatus> =
        AHashSet::from_iter([OrderStatus::Initialized, OrderStatus::Submitted]);
    let early_orders = own_book.bids_as_map(Some(&early_statuses), None, None);
    let early_order_count: usize = early_orders.values().map(std::vec::Vec::len).sum();
    assert_eq!(
        early_order_count, 2,
        "Expected 2 orders with INITIALIZED or SUBMITTED status"
    );

    let price_100 = dec!(1.00);
    let price_101 = dec!(1.01);
    assert!(
        early_orders.contains_key(&price_100),
        "Expected order at price 1.00 in early statuses"
    );
    assert!(
        early_orders.contains_key(&price_101),
        "Expected order at price 1.01 in early statuses"
    );

    // ACCEPTED + PARTIALLY_FILLED
    let active_statuses: AHashSet<OrderStatus> =
        AHashSet::from_iter([OrderStatus::Accepted, OrderStatus::PartiallyFilled]);
    let active_orders = own_book.bids_as_map(Some(&active_statuses), None, None);
    let active_order_count: usize = active_orders.values().map(std::vec::Vec::len).sum();
    assert_eq!(
        active_order_count, 2,
        "Expected 2 orders with ACCEPTED or PARTIALLY_FILLED status"
    );

    let price_102 = dec!(1.02);
    let price_103 = dec!(1.03);
    assert!(
        active_orders.contains_key(&price_102),
        "Expected order at price 1.02 in active statuses"
    );
    assert!(
        active_orders.contains_key(&price_103),
        "Expected order at price 1.03 in active statuses"
    );

    // ALL orders (no filter)
    let all_orders = own_book.bids_as_map(None, None, None);
    let all_order_count: usize = all_orders.values().map(std::vec::Vec::len).sum();
    assert_eq!(all_order_count, 4, "Expected 4 total orders in own book");

    assert!(
        all_orders.contains_key(&price_100),
        "Expected order at price 1.00 in all orders"
    );
    assert!(
        all_orders.contains_key(&price_101),
        "Expected order at price 1.01 in all orders"
    );
    assert!(
        all_orders.contains_key(&price_102),
        "Expected order at price 1.02 in all orders"
    );
    assert!(
        all_orders.contains_key(&price_103),
        "Expected order at price 1.03 in all orders"
    );
}

#[rstest]
fn test_own_book_status_integrity_during_transitions() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        debug: false,
        snapshot_orders: false,
        snapshot_positions: false,
        manage_own_order_books: true, // Enable own order book management
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let prices = ["1.00", "1.01", "1.02"];
    let mut orders = Vec::new();

    for (i, price) in prices.iter().enumerate() {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from(format!(
                "O-20240101-000000-001-00{}-1",
                i + 1
            )))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100_000))
            .price(Price::from_str(price).unwrap())
            .build();

        execution_engine
            .cache()
            .borrow_mut()
            .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
            .unwrap();

        // Submit and process to ACCEPTED
        let submit_order = SubmitOrder::from_order(
            &order,
            trader_id,
            Some(ClientId::from("STUB")),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );
        execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

        let submitted_event = TestOrderEventStubs::submitted(&order, account_id);
        execution_engine.process(&submitted_event);

        let accepted_event = TestOrderEventStubs::accepted(
            &order,
            account_id,
            VenueOrderId::from(format!("V-00{}", i + 1)),
        );
        execution_engine.process(&accepted_event);

        orders.push(order);
    }

    {
        let cache = execution_engine.cache().borrow();
        let own_book = cache
            .try_own_order_book(&instrument.id)
            .expect("Own order book should exist");

        let accepted_statuses: AHashSet<OrderStatus> = AHashSet::from_iter([OrderStatus::Accepted]);
        let accepted_orders = own_book.bids_as_map(Some(&accepted_statuses), None, None);
        assert_eq!(accepted_orders.len(), 3, "Expected 3 accepted orders");

        for (price, order) in prices.iter().zip(&orders) {
            let price_decimal = Decimal::from_str(price).unwrap();
            assert!(
                accepted_orders.contains_key(&price_decimal),
                "Expected order at price {price}"
            );

            let orders_at_price = &accepted_orders[&price_decimal];
            assert!(
                orders_at_price
                    .iter()
                    .any(|o| o.client_order_id == order.client_order_id()),
                "Expected order {} at price {}",
                order.client_order_id(),
                price
            );
        }
    }

    // Test case 1: Order transitions from ACCEPTED to PARTIALLY_FILLED
    // Partially fill order 1 (index 1, price 1.01)
    let cached_order_1 = {
        let cache = execution_engine.cache().borrow();
        cache
            .order(&orders[1].client_order_id())
            .expect("Order should exist in cache")
            .clone()
    };

    let partial_fill_event = TestOrderEventStubs::filled(
        &cached_order_1,
        &InstrumentAny::CurrencyPair(instrument.clone()),
        None,                         // trade_id
        Some(PositionId::new("1")),   // position_id
        None,                         // last_px
        Some(Quantity::from(50_000)), // last_qty - partial fill
        None,                         // liquidity_side
        None,                         // commission
        None,                         // ts_filled_ns
        None,                         // account_id
    );
    execution_engine.process(&partial_fill_event);
    {
        let cache = execution_engine.cache().borrow();
        let own_book = cache
            .try_own_order_book(&instrument.id)
            .expect("Own order book should exist");

        let partially_filled_statuses: AHashSet<OrderStatus> =
            AHashSet::from_iter([OrderStatus::PartiallyFilled]);
        let partially_filled_orders =
            own_book.bids_as_map(Some(&partially_filled_statuses), None, None);
        assert_eq!(
            partially_filled_orders.len(),
            1,
            "Expected 1 partially filled order"
        );

        let price_101 = dec!(1.01);
        assert!(
            partially_filled_orders.contains_key(&price_101),
            "Expected partially filled order at price 1.01"
        );

        let accepted_statuses: AHashSet<OrderStatus> = AHashSet::from_iter([OrderStatus::Accepted]);
        let accepted_after_partial = own_book.bids_as_map(Some(&accepted_statuses), None, None);
        assert_eq!(
            accepted_after_partial.len(),
            2,
            "Expected 2 accepted orders after partial fill"
        );
        assert!(
            !accepted_after_partial.contains_key(&price_101),
            "Order at 1.01 should not be in accepted status"
        );
    }

    // Test case 2: Order transitions from ACCEPTED to CANCELED
    // Cancel order 2 (index 2, price 1.02)
    let cancel_event =
        TestOrderEventStubs::canceled(&orders[2], account_id, Some(VenueOrderId::from("V-003")));
    execution_engine.process(&cancel_event);
    {
        let cache = execution_engine.cache().borrow();
        let own_book = cache
            .try_own_order_book(&instrument.id)
            .expect("Own order book should exist");

        let canceled_statuses: AHashSet<OrderStatus> = AHashSet::from_iter([OrderStatus::Canceled]);
        let canceled_orders = own_book.bids_as_map(Some(&canceled_statuses), None, None);
        assert_eq!(
            canceled_orders.len(),
            0,
            "CANCELED orders should not appear in the book"
        );

        let accepted_statuses: AHashSet<OrderStatus> = AHashSet::from_iter([OrderStatus::Accepted]);
        let accepted_after_cancel = own_book.bids_as_map(Some(&accepted_statuses), None, None);
        assert_eq!(
            accepted_after_cancel.len(),
            1,
            "Expected 1 accepted order after cancellation"
        );

        let price_102 = dec!(1.02);
        assert!(
            !accepted_after_cancel.contains_key(&price_102),
            "Canceled order should not be in accepted status"
        );
    }

    // Test case 3: Order transitions from ACCEPTED to PARTIALLY_FILLED to FILLED
    // First partial fill on order 0 (index 0, price 1.00)
    let cached_order_0 = {
        let cache = execution_engine.cache().borrow();
        cache
            .order(&orders[0].client_order_id())
            .expect("Order should exist in cache")
            .clone()
    };

    let first_partial_fill = TestOrderEventStubs::filled(
        &cached_order_0,
        &InstrumentAny::CurrencyPair(instrument.clone()),
        Some(TradeId::new("001")),    // trade_id
        None,                         // position_id
        None,                         // last_px
        Some(Quantity::from(50_000)), // last_qty - partial fill
        None,                         // liquidity_side
        None,                         // commission
        None,                         // ts_filled_ns
        None,                         // account_id
    );
    execution_engine.process(&first_partial_fill);

    {
        let cache = execution_engine.cache().borrow();
        let own_book = cache
            .try_own_order_book(&instrument.id)
            .expect("Own order book should exist");

        let partially_filled_statuses: AHashSet<OrderStatus> =
            AHashSet::from_iter([OrderStatus::PartiallyFilled]);
        let partially_after_first =
            own_book.bids_as_map(Some(&partially_filled_statuses), None, None);
        assert_eq!(
            partially_after_first.len(),
            2,
            "Expected 2 partially filled orders"
        );

        let price_100 = dec!(1.00);
        assert!(
            partially_after_first.contains_key(&price_100),
            "Expected partially filled order at price 1.00"
        );
    }

    // Complete fill (remaining quantity)
    let cached_order_0_updated = {
        let cache = execution_engine.cache().borrow();
        cache
            .order(&orders[0].client_order_id())
            .expect("Order should exist in cache")
            .clone()
    };

    let complete_fill = TestOrderEventStubs::filled(
        &cached_order_0_updated,
        &InstrumentAny::CurrencyPair(instrument.clone()),
        Some(TradeId::new("002")),    // trade_id
        None,                         // position_id
        None,                         // last_px
        Some(Quantity::from(50_000)), // last_qty - remaining quantity
        None,                         // liquidity_side
        None,                         // commission
        None,                         // ts_filled_ns
        None,                         // account_id
    );
    execution_engine.process(&complete_fill);

    // Final verification
    {
        let cache = execution_engine.cache().borrow();
        let own_book = cache
            .try_own_order_book(&instrument.id)
            .expect("Own order book should exist");

        let partially_filled_statuses: AHashSet<OrderStatus> =
            AHashSet::from_iter([OrderStatus::PartiallyFilled]);
        let partially_after_complete =
            own_book.bids_as_map(Some(&partially_filled_statuses), None, None);
        assert_eq!(
            partially_after_complete.len(),
            1,
            "Expected 1 partially filled order after complete fill"
        );

        let order_0_cached = cache
            .order(&orders[0].client_order_id())
            .expect("Order 0 should exist");
        let order_1_cached = cache
            .order(&orders[1].client_order_id())
            .expect("Order 1 should exist");
        let order_2_cached = cache
            .order(&orders[2].client_order_id())
            .expect("Order 2 should exist");

        assert_eq!(
            order_0_cached.status(),
            OrderStatus::Filled,
            "Order 0 should be FILLED"
        );
        assert_eq!(
            order_1_cached.status(),
            OrderStatus::PartiallyFilled,
            "Order 1 should be PARTIALLY_FILLED"
        );
        assert_eq!(
            order_2_cached.status(),
            OrderStatus::Canceled,
            "Order 2 should be CANCELED"
        );

        let all_orders = own_book.bids_as_map(None, None, None);
        let price_101 = dec!(1.01);
        assert!(
            all_orders.contains_key(&price_101),
            "Order at price 1.01 should exist in own book"
        );

        // FILLED orders should not appear in the own book
        let filled_statuses: AHashSet<OrderStatus> = AHashSet::from_iter([OrderStatus::Filled]);
        let filled_orders = own_book.bids_as_map(Some(&filled_statuses), None, None);
        assert_eq!(
            filled_orders.len(),
            0,
            "FILLED orders should not appear in the own book"
        );
    }
}

#[rstest]
fn test_get_external_client_ids_when_none_configured(execution_engine: ExecutionEngine) {
    let external_ids = execution_engine.get_external_client_ids();
    assert!(external_ids.is_empty());
}

#[rstest]
fn test_get_external_client_ids_returns_configured_ids() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        external_clients: Some(vec![
            ClientId::from("EXTERNAL-1"),
            ClientId::from("EXTERNAL-2"),
        ]),
        ..Default::default()
    };
    let engine = ExecutionEngine::new(clock, cache, Some(config));

    let external_ids = engine.get_external_client_ids();
    assert_eq!(external_ids.len(), 2);
    assert!(external_ids.contains(&ClientId::from("EXTERNAL-1")));
    assert!(external_ids.contains(&ClientId::from("EXTERNAL-2")));
}

#[rstest]
fn test_get_external_order_claim_when_none_registered(execution_engine: ExecutionEngine) {
    let instrument_id = InstrumentId::from("EUR/USD.SIM");
    let claim = execution_engine.get_external_order_claim(&instrument_id);
    assert!(claim.is_none());
}

#[rstest]
fn test_register_and_get_external_order_claim(mut execution_engine: ExecutionEngine) {
    let strategy_id = StrategyId::from("TEST-001");
    let instrument_id = InstrumentId::from("EUR/USD.SIM");
    let mut claims = HashSet::new();
    claims.insert(instrument_id);

    execution_engine
        .register_external_order_claims(strategy_id, &claims)
        .unwrap();

    let claim = execution_engine.get_external_order_claim(&instrument_id);
    assert_eq!(claim, Some(strategy_id));
}

#[rstest]
fn test_register_external_order_claims_duplicate_fails(mut execution_engine: ExecutionEngine) {
    let strategy_id_1 = StrategyId::from("TEST-001");
    let strategy_id_2 = StrategyId::from("TEST-002");
    let instrument_id = InstrumentId::from("EUR/USD.SIM");

    let mut claims = HashSet::new();
    claims.insert(instrument_id);

    execution_engine
        .register_external_order_claims(strategy_id_1, &claims)
        .unwrap();

    let result = execution_engine.register_external_order_claims(strategy_id_2, &claims);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("already exists for")
    );
}

#[rstest]
fn test_register_external_order_claims_is_atomic(mut execution_engine: ExecutionEngine) {
    let strategy_id_1 = StrategyId::from("TEST-001");
    let strategy_id_2 = StrategyId::from("TEST-002");
    let instrument_id_1 = InstrumentId::from("EUR/USD.SIM");
    let instrument_id_2 = InstrumentId::from("GBP/USD.SIM");
    let instrument_id_3 = InstrumentId::from("AUD/USD.SIM");

    let mut initial_claims = HashSet::new();
    initial_claims.insert(instrument_id_2);
    execution_engine
        .register_external_order_claims(strategy_id_1, &initial_claims)
        .unwrap();

    // Try to register multiple claims where one conflicts
    let mut conflicting_claims = HashSet::new();
    conflicting_claims.insert(instrument_id_1);
    conflicting_claims.insert(instrument_id_2); // Already claimed
    conflicting_claims.insert(instrument_id_3);

    let result =
        execution_engine.register_external_order_claims(strategy_id_2, &conflicting_claims);
    assert!(result.is_err());

    assert_eq!(
        execution_engine.get_external_order_claim(&instrument_id_1),
        None
    );
    assert_eq!(
        execution_engine.get_external_order_claim(&instrument_id_2),
        Some(strategy_id_1)
    );
    assert_eq!(
        execution_engine.get_external_order_claim(&instrument_id_3),
        None
    );
}

#[rstest]
fn test_get_external_order_claims_instruments(mut execution_engine: ExecutionEngine) {
    let strategy_id = StrategyId::from("TEST-001");
    let instrument_id_1 = InstrumentId::from("EUR/USD.SIM");
    let instrument_id_2 = InstrumentId::from("GBP/USD.SIM");

    let mut claims = HashSet::new();
    claims.insert(instrument_id_1);
    claims.insert(instrument_id_2);

    execution_engine
        .register_external_order_claims(strategy_id, &claims)
        .unwrap();

    let instruments = execution_engine.get_external_order_claims_instruments();
    assert_eq!(instruments.len(), 2);
    assert!(instruments.contains(&instrument_id_1));
    assert!(instruments.contains(&instrument_id_2));
}

#[rstest]
fn test_register_oms_type_for_strategy(mut execution_engine: ExecutionEngine) {
    assert_registered_oms_resolution(
        &mut execution_engine,
        OmsType::Netting,
        &[OmsType::Hedging],
        OmsType::Hedging,
    );
}

#[rstest]
fn test_register_oms_type_allows_override(mut execution_engine: ExecutionEngine) {
    assert_registered_oms_resolution(
        &mut execution_engine,
        OmsType::Hedging,
        &[OmsType::Hedging, OmsType::Netting],
        OmsType::Netting,
    );
}

fn assert_registered_oms_resolution(
    execution_engine: &mut ExecutionEngine,
    default_oms: OmsType,
    registrations: &[OmsType],
    expected_oms: OmsType,
) {
    let (_, mut fill, _) = prepare_leg_fill_without_order(execution_engine);
    fill.strategy_id = StrategyId::from("TEST-001");
    let supplied_position_id = PositionId::from("VENUE-POSITION-OVERRIDE");
    fill.position_id = Some(supplied_position_id);
    execution_engine.register_default_client(Box::new(StubExecutionClient::new(
        ClientId::from("DEFAULT"),
        fill.account_id,
        Venue::from("DEFAULT"),
        default_oms,
        None,
    )));

    for oms_type in registrations {
        execution_engine.register_oms_type(fill.strategy_id, *oms_type);
    }

    execution_engine.process(&OrderEventAny::Filled(fill.clone()));

    let expected_position_id = if expected_oms == OmsType::Hedging {
        supplied_position_id
    } else {
        PositionId::new(format!("{}-{}", fill.instrument_id, fill.strategy_id))
    };

    let cache = execution_engine.cache().borrow();
    let positions = cache.positions_open(None, None, None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].id, expected_position_id);
    assert_eq!(positions[0].quantity, Quantity::from(1));
    assert_eq!(positions[0].account_id, fill.account_id);
    assert_eq!(cache.oms_type(&expected_position_id), Some(expected_oms));
}

#[rstest]
fn test_get_clients_for_orders_empty_list(execution_engine: ExecutionEngine) {
    let orders: Vec<OrderAny> = vec![];
    let clients = execution_engine.get_clients_for_orders(&orders);
    assert!(clients.is_empty());
}

#[rstest]
fn test_get_clients_for_orders_with_default_client(
    mut execution_engine: ExecutionEngine,
    stub_client: StubExecutionClient,
) {
    let client_id = stub_client.client_id();

    execution_engine.register_default_client(Box::new(stub_client));

    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100"))
        .build();

    let clients = execution_engine.get_clients_for_orders(&[order]);
    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0].client_id(), client_id);
}

#[rstest]
fn test_set_manage_own_order_books(mut execution_engine: ExecutionEngine) {
    assert!(!execution_engine.config().manage_own_order_books);

    execution_engine.set_manage_own_order_books(true);
    assert!(execution_engine.config().manage_own_order_books);

    execution_engine.set_manage_own_order_books(false);
    assert!(!execution_engine.config().manage_own_order_books);
}

#[rstest]
#[case("100000", "150000", "0 USD", "0 USD", "0 USD")]
#[case("1.00", "2.00", "0.000002 USD", "0.000001 USD", "0.000001 USD")]
#[case("0.90", "1.00", "0.006000 USD", "0.005400 USD", "0.000600 USD")]
fn test_netting_flip_creates_snapshot(
    mut execution_engine: ExecutionEngine,
    #[case] opening_qty: &str,
    #[case] reversal_qty: &str,
    #[case] commission: &str,
    #[case] closing_commission: &str,
    #[case] opening_commission: &str,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let order1 = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(opening_qty))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order1.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let position_id = PositionId::new(format!("{}-{strategy_id}", instrument.id));

    execution_engine.process(&TestOrderEventStubs::submitted(
        &order1,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order1,
        AccountId::test_default(),
        VenueOrderId::from("V-1"),
    ));
    execution_engine.process(&TestOrderEventStubs::filled(
        &order1,
        &instrument.clone().into(),
        Some(TradeId::new("T-1")),
        Some(position_id),
        Some(Price::from("1")),
        None,
        None,
        Some(Money::zero(Currency::USD())),
        None,
        Some(AccountId::test_default()),
    ));

    {
        let cache = execution_engine.cache().borrow();
        assert!(
            cache.position_snapshot_bytes(&position_id).is_none(),
            "Should have no snapshots before flip"
        );
    }

    let order2 = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-2"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(reversal_qty))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order2.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine.process(&TestOrderEventStubs::submitted(
        &order2,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order2,
        AccountId::test_default(),
        VenueOrderId::from("V-2"),
    ));
    execution_engine.process(&TestOrderEventStubs::filled(
        &order2,
        &instrument.into(),
        Some(TradeId::new("T-2")),
        Some(position_id),
        Some(Price::from("1")),
        None,
        None,
        Some(Money::from_str_exact(commission).unwrap()),
        None,
        Some(AccountId::test_default()),
    ));

    let cache = execution_engine.cache().borrow();
    assert!(
        cache.position_snapshot_bytes(&position_id).is_some(),
        "Should have snapshot after NETTING flip"
    );

    let position = cache.position(&position_id).unwrap();
    assert_eq!(position.side, PositionSide::Short);
    assert!(!position.is_closed());
    let expected_qty = Quantity::from(reversal_qty)
        .checked_sub(Quantity::from(opening_qty))
        .unwrap();
    assert_eq!(position.quantity, expected_qty);
    let closed = cache.position_snapshots(Some(&position_id), None);
    assert_eq!(closed.len(), 1);
    let closing_fee = Money::from_str_exact(closing_commission).unwrap();
    let opening_fee = Money::from_str_exact(opening_commission).unwrap();
    assert_eq!(closed[0].commissions(), vec![closing_fee]);
    assert_eq!(closed[0].realized_pnl, Some(-closing_fee));
    assert_eq!(position.commissions(), vec![opening_fee]);
    assert_eq!(position.realized_pnl, Some(-opening_fee));
    assert_eq!(
        closing_fee.checked_add(opening_fee),
        Some(Money::from_str_exact(commission).unwrap())
    );

    assert!(cache.is_position_open(&position_id));
    assert!(!cache.is_position_closed(&position_id));
}

#[rstest]
#[case::opening_fee("1.00", "1.0000", "1.0000", "0.000001 USD", "-0.000001 USD")]
#[case::micro_profit("0.01", "0.1234", "0.1235", "0 USD", "0.000001 USD")]
fn test_netting_preserves_micro_fee_and_profit(
    mut execution_engine: ExecutionEngine,
    #[case] quantity: &str,
    #[case] opening_px: &str,
    #[case] closing_px: &str,
    #[case] opening_fee: &str,
    #[case] expected_pnl: &str,
) {
    let instrument = audusd_sim();
    let strategy_id = StrategyId::test_default();
    let position_id = PositionId::new(format!("{}-{strategy_id}", instrument.id));
    let client_id = ClientId::from("STUB");

    let stub_client = StubExecutionClient::new(
        client_id,
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();
    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.add_instrument(instrument.clone().into()).unwrap();
        cache.add_account(CashAccount::default().into()).unwrap();
    }

    let fee = Money::from_str_exact(opening_fee).unwrap();

    for (index, side, price, commission) in [
        (1, OrderSide::Buy, opening_px, fee),
        (2, OrderSide::Sell, closing_px, Money::zero(Currency::USD())),
    ] {
        let order = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(strategy_id)
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::new(format!("O-MICRO-{index}")))
            .side(side)
            .quantity(Quantity::from(quantity))
            .build();
        execution_engine
            .cache()
            .borrow_mut()
            .add_order(order.clone(), None, Some(client_id), true)
            .unwrap();
        execution_engine.process(&TestOrderEventStubs::submitted(
            &order,
            AccountId::test_default(),
        ));
        execution_engine.process(&TestOrderEventStubs::accepted(
            &order,
            AccountId::test_default(),
            VenueOrderId::new(format!("V-MICRO-{index}")),
        ));
        let fill = TestOrderEventStubs::filled(
            &order,
            &instrument.clone().into(),
            Some(TradeId::new(format!("T-MICRO-{index}"))),
            Some(position_id),
            Some(Price::from(price)),
            None,
            None,
            Some(commission),
            None,
            Some(AccountId::test_default()),
        );
        execution_engine.process(&fill);
        if index == 1 {
            let cache = execution_engine.cache().borrow();
            let position = cache.position(&position_id).unwrap();
            assert_eq!(position.realized_pnl, Some(-fee));
            assert_eq!(position.quantity, Quantity::from(quantity));
        }
    }

    let cache = execution_engine.cache().borrow();
    let position = cache.position(&position_id).unwrap();

    assert_eq!(
        position.realized_pnl,
        Some(Money::from_str_exact(expected_pnl).unwrap())
    );
    assert_eq!(position.commissions(), vec![fee]);
    assert_eq!(position.quantity, Quantity::zero(position.size_precision));
    assert_eq!(position.signed_qty, Decimal::ZERO);
    assert_eq!(position.cost_open, Decimal::ZERO);
    assert_eq!(position.realized_pnl_remainder, Decimal::ZERO);
    assert!(cache.is_position_closed(&position_id));
}

#[rstest]
fn test_hedging_flip_no_snapshot(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Hedging,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let order1 = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order1.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let position_id1 = PositionId::from("P-19700101-000000-000-001-1");

    execution_engine.process(&TestOrderEventStubs::submitted(
        &order1,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order1,
        AccountId::test_default(),
        VenueOrderId::from("V-1"),
    ));
    execution_engine.process(&TestOrderEventStubs::filled(
        &order1,
        &instrument.clone().into(),
        Some(TradeId::new("T-1")),
        Some(position_id1),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    ));

    let order2 = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-2"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(150_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order2.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine.process(&TestOrderEventStubs::submitted(
        &order2,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order2,
        AccountId::test_default(),
        VenueOrderId::from("V-2"),
    ));
    execution_engine.process(&TestOrderEventStubs::filled(
        &order2,
        &instrument.into(),
        Some(TradeId::new("T-2")),
        Some(position_id1),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    ));

    let cache = execution_engine.cache().borrow();
    assert!(
        cache.position_snapshot_bytes(&position_id1).is_none(),
        "HEDGING mode should not create snapshots (new position ID used)"
    );

    // Original position should be closed
    let position1 = cache.position(&position_id1).unwrap();
    assert!(position1.is_closed());

    // New flipped position should exist with different ID
    let positions = cache.positions_open(None, None, None, None, None);
    assert_eq!(positions.len(), 1, "Should have 1 open position");
    assert_ne!(
        positions[0].id, position_id1,
        "Flipped position should have new ID"
    );
    assert_eq!(positions[0].side, PositionSide::Short);
    assert_eq!(positions[0].quantity, Quantity::from(50_000));
}

#[rstest]
fn test_netting_reopen_creates_snapshot(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let account = CashAccount::default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account.into())
        .unwrap();

    let position_id = PositionId::new(format!("{}-{strategy_id}", instrument.id));

    // Open LONG position
    let order1 = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order1.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine.process(&TestOrderEventStubs::submitted(
        &order1,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order1,
        AccountId::test_default(),
        VenueOrderId::from("V-1"),
    ));
    execution_engine.process(&TestOrderEventStubs::filled(
        &order1,
        &instrument.clone().into(),
        Some(TradeId::new("T-1")),
        Some(position_id),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    ));

    // Close to FLAT
    let order2 = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-2"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order2.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine.process(&TestOrderEventStubs::submitted(
        &order2,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order2,
        AccountId::test_default(),
        VenueOrderId::from("V-2"),
    ));
    execution_engine.process(&TestOrderEventStubs::filled(
        &order2,
        &instrument.clone().into(),
        Some(TradeId::new("T-2")),
        Some(position_id),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    ));

    {
        let cache = execution_engine.cache().borrow();
        let position = cache.position(&position_id).unwrap();
        assert!(position.is_closed());
        assert!(cache.is_position_closed(&position_id));
    }

    let order3 = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-3"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(50_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order3.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine.process(&TestOrderEventStubs::submitted(
        &order3,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order3,
        AccountId::test_default(),
        VenueOrderId::from("V-3"),
    ));
    execution_engine.process(&TestOrderEventStubs::filled(
        &order3,
        &instrument.into(),
        Some(TradeId::new("T-3")),
        Some(position_id),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    ));

    let cache = execution_engine.cache().borrow();
    assert!(
        cache.position_snapshot_bytes(&position_id).is_some(),
        "Should have snapshot after NETTING reopen"
    );

    let position = cache.position(&position_id).unwrap();
    assert_eq!(position.side, PositionSide::Long);
    assert!(!position.is_closed());
    assert_eq!(position.quantity, Quantity::from(50_000));

    assert!(cache.is_position_open(&position_id));
    assert!(!cache.is_position_closed(&position_id));
}

#[rstest]
#[case::matching_orders("O-FLIP", "O-FLIP", 200_000, 100_000, OrderStatus::Filled)]
#[case::unrelated_opening_order("O-OTHER", "O-FLIP", 150_000, 50_000, OrderStatus::PartiallyFilled)]
#[case::unrelated_closing_order("O-FLIP", "O-OTHER", 150_000, 50_000, OrderStatus::PartiallyFilled)]
fn test_hedging_flip_remainders_require_matching_orders(
    mut execution_engine: ExecutionEngine,
    #[case] opening_order_id: &str,
    #[case] closing_order_id: &str,
    #[case] expected_filled_qty: u64,
    #[case] expected_position_qty: u64,
    #[case] expected_status: OrderStatus,
    #[values(false, true)] rebuild_index: bool,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    execution_engine.register_oms_type(strategy_id, OmsType::Hedging);
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Hedging,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();

    let position_id = PositionId::from("P-19700101-000000-000-001-1");
    let opening_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            opening_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(
        &opening_order,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &opening_order,
        AccountId::test_default(),
        VenueOrderId::from("V-1"),
    ));
    execution_engine.process(&TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &opening_order),
        &instrument.clone().into(),
        Some(TradeId::new("T-OPEN")),
        Some(position_id),
        Some(Price::from("1.00000")),
        None,
        None,
        Some(Money::from("0 USD")),
        None,
        Some(AccountId::test_default()),
    ));

    let reversal_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-FLIP"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(200_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            reversal_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(
        &reversal_order,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &reversal_order,
        AccountId::test_default(),
        VenueOrderId::from("V-FLIP"),
    ));
    execution_engine.process(&TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &reversal_order),
        &instrument.clone().into(),
        Some(TradeId::new("T-FLIP")),
        Some(position_id),
        Some(Price::from("1.00010")),
        Some(Quantity::from(150_000)),
        None,
        Some(Money::from("0 USD")),
        None,
        Some(AccountId::test_default()),
    ));

    // Isolate each relationship check while keeping both position IDs virtual
    let flipped_position_id = {
        let mut cache = execution_engine.cache().borrow_mut();
        let flipped_position_id = *cache
            .position_id(&reversal_order.client_order_id())
            .unwrap();

        if rebuild_index {
            cache.clear_index();
            cache.build_index();
            assert_eq!(
                cache.position_id(&reversal_order.client_order_id()),
                Some(&flipped_position_id)
            );
        }

        if ClientOrderId::from(opening_order_id) != reversal_order.client_order_id() {
            let mut position = cache.position_mut(&flipped_position_id).unwrap();
            position.opening_order_id = ClientOrderId::from(opening_order_id);

            let PositionReplayEvent::Filled(fill) = position.replay_events.last_mut().unwrap()
            else {
                unreachable!()
            };

            assert_eq!(fill.trade_id, TradeId::from("T-FLIP"));
            fill.client_order_id = ClientOrderId::from(opening_order_id);
        }

        if ClientOrderId::from(closing_order_id) != reversal_order.client_order_id() {
            let mut position = cache.position_mut(&position_id).unwrap();
            position.closing_order_id = Some(ClientOrderId::from(closing_order_id));

            let PositionReplayEvent::Filled(fill) = position.replay_events.last_mut().unwrap()
            else {
                unreachable!()
            };

            assert_eq!(fill.trade_id, TradeId::from("T-FLIP"));
            fill.client_order_id = ClientOrderId::from(closing_order_id);
        }
        flipped_position_id
    };

    // Two remainders, not one: applying the first writes the cached flipped ID onto the
    // order, so a predicate reading the order's own position ID accepts this one and
    // rejects the next.
    let first_remainder_trade_id = TradeId::new("T-REMAINDER-1");
    let second_remainder_trade_id = TradeId::new("T-REMAINDER-2");

    for trade_id in [first_remainder_trade_id, second_remainder_trade_id] {
        if expected_status == OrderStatus::Filled {
            assert_eq!(
                execution_engine
                    .cache()
                    .borrow()
                    .hedging_flip_position_ids(reversal_order.client_order_id())
                    .unwrap(),
                Some([position_id, flipped_position_id]),
            );
        }

        let partially_filled_order = cached_order_or(&execution_engine, &reversal_order);
        execution_engine.process(&TestOrderEventStubs::filled(
            &partially_filled_order,
            &instrument.clone().into(),
            Some(trade_id),
            Some(position_id),
            None,
            Some(Quantity::from(25_000)),
            None,
            None,
            None,
            Some(AccountId::test_default()),
        ));
    }

    let cache = execution_engine.cache().borrow();
    let filled_order = cache.order(&reversal_order.client_order_id()).unwrap();
    assert_eq!(filled_order.status(), expected_status);
    assert_eq!(
        filled_order.filled_qty(),
        Quantity::from(expected_filled_qty)
    );
    assert_eq!(
        cache.position_id(&reversal_order.client_order_id()),
        Some(&flipped_position_id)
    );

    let original = cache.position(&position_id).unwrap();
    assert!(original.is_closed());
    assert_eq!(original.quantity, Quantity::from(0));
    assert_eq!(
        original.closing_order_id,
        Some(ClientOrderId::from(closing_order_id))
    );

    let positions = cache.positions_open(None, None, None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].id, flipped_position_id);
    assert_ne!(flipped_position_id, position_id);
    assert_eq!(
        positions[0].opening_order_id,
        ClientOrderId::from(opening_order_id)
    );
    assert_eq!(positions[0].side, PositionSide::Short);
    assert_eq!(positions[0].quantity, Quantity::from(expected_position_qty));
    assert_eq!(
        positions[0].trade_ids.contains(&first_remainder_trade_id),
        expected_status == OrderStatus::Filled
    );
    assert_eq!(
        positions[0].trade_ids.contains(&second_remainder_trade_id),
        expected_status == OrderStatus::Filled
    );
}

#[rstest]
fn test_hedging_flip_remainder_reopens_a_closed_flipped_position(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    execution_engine.register_oms_type(strategy_id, OmsType::Hedging);
    let instrument = audusd_sim();

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Hedging,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();

    let position_id = PositionId::from("P-19700101-000000-000-001-1");
    let opening_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            opening_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(
        &opening_order,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &opening_order,
        AccountId::test_default(),
        VenueOrderId::from("V-1"),
    ));
    execution_engine.process(&TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &opening_order),
        &instrument.clone().into(),
        Some(TradeId::new("T-OPEN")),
        Some(position_id),
        Some(Price::from("1.00000")),
        None,
        None,
        Some(Money::from("0 USD")),
        None,
        Some(AccountId::test_default()),
    ));

    let reversal_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-FLIP"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(200_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            reversal_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(
        &reversal_order,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &reversal_order,
        AccountId::test_default(),
        VenueOrderId::from("V-FLIP"),
    ));
    execution_engine.process(&TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &reversal_order),
        &instrument.clone().into(),
        Some(TradeId::new("T-FLIP")),
        Some(position_id),
        Some(Price::from("1.00010")),
        Some(Quantity::from(150_000)),
        None,
        Some(Money::from("0 USD")),
        None,
        Some(AccountId::test_default()),
    ));

    let flipped_position_id = {
        let cache = execution_engine.cache().borrow();
        let open = cache.positions_open(None, None, None, None, None);
        assert_eq!(open.len(), 1);
        open[0].id
    };

    // Close the flipped position with a different order, so the remainder below
    // arrives while the position its order is indexed to is already closed.
    let closing_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-CLOSE"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(50_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            closing_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(
        &closing_order,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &closing_order,
        AccountId::test_default(),
        VenueOrderId::from("V-CLOSE"),
    ));
    execution_engine.process(&TestOrderEventStubs::filled(
        &cached_order_or(&execution_engine, &closing_order),
        &instrument.clone().into(),
        Some(TradeId::new("T-CLOSE")),
        Some(flipped_position_id),
        Some(Price::from("1.00002")),
        None,
        None,
        Some(Money::from("0 USD")),
        None,
        Some(AccountId::test_default()),
    ));

    let remainder_trade_id = TradeId::new("T-REMAINDER");
    let partially_filled_order = cached_order_or(&execution_engine, &reversal_order);
    execution_engine.process(&TestOrderEventStubs::filled(
        &partially_filled_order,
        &instrument.clone().into(),
        Some(remainder_trade_id),
        Some(position_id),
        Some(Price::from("1.00006")),
        Some(Quantity::from(25_000)),
        None,
        Some(Money::from("0 USD")),
        None,
        Some(AccountId::test_default()),
    ));
    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.clear_index();
        cache.build_index();
    }

    assert_eq!(
        execution_engine
            .cache()
            .borrow()
            .hedging_flip_position_ids(reversal_order.client_order_id())
            .unwrap(),
        Some([position_id, flipped_position_id]),
    );
    let second_remainder_trade_id = TradeId::new("T-REMAINDER-2");
    let partially_filled_order = cached_order_or(&execution_engine, &reversal_order);
    execution_engine.process(&TestOrderEventStubs::filled(
        &partially_filled_order,
        &instrument.into(),
        Some(second_remainder_trade_id),
        Some(position_id),
        Some(Price::from("1.00006")),
        Some(Quantity::from(25_000)),
        None,
        Some(Money::from("0 USD")),
        None,
        Some(AccountId::test_default()),
    ));

    let cache = execution_engine.cache().borrow();
    let filled_order = cache.order(&reversal_order.client_order_id()).unwrap();
    assert_eq!(filled_order.filled_qty(), Quantity::from(200_000));

    // The remainder reopens the flipped ID rather than being dropped: the engine
    // routes a fill naming a closed position to its standard Hedging reopen.
    let reopened = cache.position(&flipped_position_id).unwrap();
    assert!(reopened.is_open());
    assert_eq!(reopened.side, PositionSide::Short);
    assert_eq!(reopened.quantity, Quantity::from(50_000));
    assert!(reopened.trade_ids.contains(&remainder_trade_id));
    assert!(reopened.trade_ids.contains(&second_remainder_trade_id));
    assert!(reopened.requires_replay_state());
    assert!(cache.position(&position_id).unwrap().is_closed());

    // The closed flipped cycle is archived before its ID is reused: short 50,000 opened at
    // 1.00010 by the flip and closed at 1.00002, so the realized PnL totals that read
    // closed cycles from the snapshots keep the earlier 4.00 USD after the reopen.
    let snapshots = cache.position_snapshots(Some(&flipped_position_id), None);
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].realized_pnl, Some(Money::from("4.00 USD")));
    assert_eq!(reopened.realized_pnl, Some(Money::from("0 USD")));
}

fn setup_netting_snapshot_engine(
    execution_engine: &mut ExecutionEngine,
    instrument: &CurrencyPair,
) {
    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();
}

#[rstest]
#[case::opening_fragment((25_000, false, 0, 25_000, false, false))]
#[case::entire_opening_fragment((50_000, false, 0, 0, false, false))]
#[case::closing_fragment((75_000, false, 25_000, 0, false, false))]
#[case::entire_split((150_000, false, 100_000, 0, false, false))]
#[case::ambiguous_partial((75_000, true, 25_000, 50_000, true, false))]
#[case::ambiguous_full((150_000, true, 100_000, 50_000, true, false))]
#[case::ambiguous_missing_source((150_000, true, 100_000, 50_000, true, true))]
fn test_hedging_flip_void_recomputes_route(
    mut execution_engine: ExecutionEngine,
    #[case] correction: (u64, bool, u64, u64, bool, bool),
    #[values("source", "destination", "absent")] supplied_position: &str,
    #[values(false, true)] rebuild_index: bool,
) {
    let (voided_qty, add_remainders, source_qty, destination_qty, ambiguous, source_proof_missing) =
        correction;
    let (source_id, destination_id) = run_hedging_flip(&mut execution_engine);
    let order_id = ClientOrderId::from("O-DURABLE-FLIP");
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());

    if add_remainders {
        for trade_id in ["T-DURABLE-REMAINDER-1", "T-DURABLE-REMAINDER-2"] {
            let order = execution_engine
                .cache()
                .borrow()
                .order(&order_id)
                .unwrap()
                .clone();
            execution_engine.process(&TestOrderEventStubs::filled(
                &order,
                &instrument,
                Some(TradeId::from(trade_id)),
                Some(source_id),
                Some(Price::from("1.00010")),
                Some(Quantity::from(25_000)),
                None,
                Some(Money::from("0.25 USD")),
                None,
                Some(AccountId::test_default()),
            ));
        }
    }

    let mut correction = build_fill_void_from_cached_fill(
        &execution_engine,
        "O-DURABLE-FLIP",
        "T-DURABLE-FLIP",
        Quantity::from(voided_qty),
    );

    let OrderEventAny::FillVoided(voided) = &mut correction else {
        unreachable!()
    };

    voided.is_reopened = true;
    voided.commission_voided = Some(
        Money::from_decimal(Decimal::from(voided_qty) / dec!(100_000), Currency::USD()).unwrap(),
    );
    execution_engine.process(&correction);

    let (order_before, source_before, destination_before) = {
        let mut cache = execution_engine.cache().borrow_mut();
        if source_proof_missing {
            cache.position_mut(&source_id).unwrap().replay_events.retain(|event| {
                !matches!(event, PositionReplayEvent::Filled(fill) if fill.client_order_id == order_id && fill.trade_id == TradeId::from("T-DURABLE-FLIP"))
            });
        }

        if rebuild_index {
            cache.clear_index();
            cache.build_index();
        }

        let source = cache.position(&source_id).unwrap().cloned();
        let destination = cache.position(&destination_id).unwrap().cloned();
        let order = cache.order(&order_id).unwrap().clone();
        assert_eq!(source.quantity, Quantity::from(source_qty));
        assert_eq!(destination.quantity, Quantity::from(destination_qty));
        assert_eq!(order.voided_qty(), Quantity::from(voided_qty));
        assert_eq!(
            order.filled_qty(),
            Quantity::from(if add_remainders { 200_000 } else { 150_000 } - voided_qty)
        );
        assert_eq!(
            cache.position_id(&order_id).copied(),
            if ambiguous {
                None
            } else if source_qty != 0 {
                Some(source_id)
            } else {
                Some(destination_id)
            }
        );
        (order, source, destination)
    };

    let supplied_id = match supplied_position {
        "source" => Some(source_id),
        "destination" => Some(destination_id),
        _ => None,
    };

    let mut fill_after_void = TestOrderEventStubs::filled(
        &order_before,
        &instrument,
        Some(TradeId::from("T-DURABLE-AFTER-VOID")),
        supplied_id,
        Some(Price::from("1.00020")),
        Some(Quantity::from(10_000)),
        None,
        Some(Money::from("0.10 USD")),
        None,
        Some(AccountId::test_default()),
    );

    let OrderEventAny::Filled(fill) = &mut fill_after_void else {
        unreachable!()
    };

    fill.position_id = supplied_id;
    execution_engine.process(&fill_after_void);

    let cache = execution_engine.cache().borrow();
    let order_after = cache.order(&order_id).unwrap();
    let source_after = cache.position(&source_id).unwrap();
    let destination_after = cache.position(&destination_id).unwrap();

    if ambiguous {
        assert_eq!(
            serde_json::to_value(&*order_after).unwrap(),
            serde_json::to_value(&order_before).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&*source_after).unwrap(),
            serde_json::to_value(&source_before).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&*destination_after).unwrap(),
            serde_json::to_value(&destination_before).unwrap()
        );
    } else {
        assert_eq!(
            order_after.filled_qty(),
            order_before.filled_qty() + Quantity::from(10_000)
        );
        assert_eq!(
            source_after.quantity,
            Quantity::from(source_qty.saturating_sub(10_000))
        );
        assert_eq!(
            destination_after.quantity,
            Quantity::from(destination_qty + if source_qty == 0 { 10_000 } else { 0 })
        );
    }
}

#[rstest]
#[case::partial_closing(75_000, 25_000)]
#[case::entire_split(150_000, 100_000)]
fn test_hedging_flip_remainders_after_void_and_second_flip(
    mut execution_engine: ExecutionEngine,
    #[case] voided_qty: u64,
    #[case] restored_qty: u64,
    #[values("source", "destination", "absent")] supplied_position: &str,
    #[values(false, true)] rebuild_index: bool,
) {
    let (source_id, destination_id) = run_hedging_flip(&mut execution_engine);
    let order_id = ClientOrderId::from("O-DURABLE-FLIP");
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let mut correction = build_fill_void_from_cached_fill(
        &execution_engine,
        "O-DURABLE-FLIP",
        "T-DURABLE-FLIP",
        Quantity::from(voided_qty),
    );

    let OrderEventAny::FillVoided(voided) = &mut correction else {
        unreachable!()
    };

    voided.is_reopened = true;
    voided.commission_voided = Some(
        Money::from_decimal(Decimal::from(voided_qty) / dec!(100_000), Currency::USD()).unwrap(),
    );
    execution_engine.process(&correction);

    let order = execution_engine
        .cache()
        .borrow()
        .order(&order_id)
        .unwrap()
        .clone();
    execution_engine.process(&TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-DURABLE-SECOND-FLIP")),
        Some(source_id),
        Some(Price::from("1.00020")),
        Some(Quantity::from(restored_qty + 25_000)),
        None,
        Some(
            Money::from_decimal(
                Decimal::from(restored_qty + 25_000) / dec!(100_000),
                Currency::USD(),
            )
            .unwrap(),
        ),
        None,
        Some(AccountId::test_default()),
    ));

    let current_id = *execution_engine
        .cache()
        .borrow()
        .position_id(&order_id)
        .unwrap();

    if rebuild_index {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.clear_index();
        cache.build_index();
    }

    let order = execution_engine
        .cache()
        .borrow()
        .order(&order_id)
        .unwrap()
        .clone();

    let supplied_id = match supplied_position {
        "source" => Some(source_id),
        "destination" => Some(current_id),
        _ => None,
    };

    let mut remainder = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-DURABLE-SECOND-REMAINDER")),
        supplied_id,
        Some(Price::from("1.00030")),
        Some(Quantity::from(25_000)),
        None,
        Some(Money::from("0.25 USD")),
        None,
        Some(AccountId::test_default()),
    );

    let OrderEventAny::Filled(fill) = &mut remainder else {
        unreachable!()
    };

    fill.position_id = supplied_id;
    execution_engine.process(&remainder);

    let cache = execution_engine.cache().borrow();
    let current = cache.position(&current_id).unwrap();
    let order = cache.order(&order_id).unwrap();
    assert_ne!(current_id, source_id);
    assert_ne!(current_id, destination_id);
    assert_eq!(order.filled_qty(), Quantity::from(150_000));
    assert_eq!(order.voided_qty(), Quantity::from(voided_qty));
    assert_eq!(current.side, PositionSide::Short);
    assert_eq!(current.quantity, Quantity::from(50_000));
    assert_eq!(current.events.len(), 2);
    assert_eq!(current.events[1].position_id, Some(current_id));
    assert_eq!(
        current.events[1].trade_id,
        TradeId::from("T-DURABLE-SECOND-REMAINDER")
    );
    assert_eq!(current.events[1].last_qty, Quantity::from(25_000));
    assert_eq!(current.events[1].commission, Some(Money::from("0.25 USD")));
    assert!(cache.position(&source_id).unwrap().is_closed());
    assert_eq!(
        cache.position(&destination_id).unwrap().quantity,
        Quantity::from(0)
    );
    assert_eq!(cache.position_id(&order_id), Some(&current_id));
    assert_eq!(
        cache.hedging_flip_position_ids(order_id).unwrap(),
        Some([source_id, current_id])
    );
}

#[rstest]
fn test_hedging_flip_rejects_uncorrected_second_split(mut execution_engine: ExecutionEngine) {
    let (source_id, destination_id) = run_hedging_flip(&mut execution_engine);
    let order_id = ClientOrderId::from("O-DURABLE-FLIP");
    let instrument = audusd_sim();

    for (action, quantity) in [("CLOSE", 50_000), ("REOPEN", 10_000)] {
        process_filled_order(
            &mut execution_engine,
            TraderId::test_default(),
            StrategyId::test_default(),
            &instrument,
            &format!("O-SECOND-{action}"),
            &format!("V-SECOND-{action}"),
            &format!("T-SECOND-{action}"),
            OrderSide::Buy,
            quantity,
            destination_id,
        );
    }

    let order = execution_engine
        .cache()
        .borrow()
        .order(&order_id)
        .unwrap()
        .clone();
    execution_engine.process(&TestOrderEventStubs::filled(
        &order,
        &instrument.clone().into(),
        Some(TradeId::from("T-UNCORRECTED-SECOND-FLIP")),
        Some(destination_id),
        Some(Price::from("1.00020")),
        Some(Quantity::from(25_000)),
        None,
        Some(Money::from("0.25 USD")),
        None,
        Some(AccountId::test_default()),
    ));

    let cache = execution_engine.cache().borrow();
    let current_id = *cache.position_id(&order_id).unwrap();
    let order_before = cache.order(&order_id).unwrap().clone();
    let position_ids = [source_id, destination_id, current_id];
    let positions_before =
        position_ids.map(|id| serde_json::to_value(&*cache.position(&id).unwrap()).unwrap());
    assert_ne!(current_id, source_id);
    assert_ne!(current_id, destination_id);
    assert_eq!(order_before.filled_qty(), Quantity::from(175_000));
    assert_eq!(order_before.voided_qty(), Quantity::from(0));
    assert_eq!(
        cache.position(&current_id).unwrap().quantity,
        Quantity::from(15_000)
    );
    assert!(
        cache
            .hedging_flip_position_ids(order_id)
            .unwrap_err()
            .to_string()
            .contains("ambiguous virtual flip history")
    );
    drop(cache);

    execution_engine.process(&TestOrderEventStubs::filled(
        &order_before,
        &instrument.into(),
        Some(TradeId::from("T-UNCORRECTED-SECOND-REMAINDER")),
        Some(current_id),
        Some(Price::from("1.00030")),
        Some(Quantity::from(25_000)),
        None,
        Some(Money::from("0.25 USD")),
        None,
        Some(AccountId::test_default()),
    ));

    let cache = execution_engine.cache().borrow();
    let positions_after =
        position_ids.map(|id| serde_json::to_value(&*cache.position(&id).unwrap()).unwrap());
    assert_eq!(
        serde_json::to_value(&*cache.order(&order_id).unwrap()).unwrap(),
        serde_json::to_value(&order_before).unwrap()
    );
    assert_eq!(positions_after, positions_before);
    assert_eq!(cache.position_id(&order_id), Some(&current_id));
}

#[rstest]
#[case::missing("missing", "missing virtual flip fragment")]
#[case::unrelated("unrelated", "missing virtual flip fragment")]
#[case::duplicate("duplicate", "ambiguous virtual flip fragments")]
fn test_hedging_flip_rejects_unproven_causation(
    mut execution_engine: ExecutionEngine,
    #[case] causation: &str,
    #[case] expected_error: &str,
    #[values("source", "destination", "absent", "unrelated")] supplied_position: &str,
) {
    let (source_id, destination_id) = run_hedging_flip(&mut execution_engine);
    let order_id = ClientOrderId::from("O-DURABLE-FLIP");
    {
        let mut cache = execution_engine.cache().borrow_mut();

        let PositionReplayEvent::Filled(mut opening) =
            cache.position(&destination_id).unwrap().replay_events[0].clone()
        else {
            unreachable!()
        };

        if causation == "duplicate" {
            opening.position_id = Some(PositionId::from("P-DUPLICATE"));
            opening.event_id = UUID4::new();
            let duplicate = Position::new(&audusd_sim().into(), opening);
            cache.add_position(&duplicate, OmsType::Hedging).unwrap();
        } else {
            opening.causation_id = if causation == "missing" {
                None
            } else {
                Some(UUID4::new())
            };

            cache.position_mut(&destination_id).unwrap().replay_events[0] =
                PositionReplayEvent::Filled(opening);
        }
    }

    let cache = execution_engine.cache().borrow();
    assert_eq!(
        cache
            .hedging_flip_position_ids(order_id)
            .unwrap_err()
            .to_string(),
        format!("{expected_error} for order {order_id}"),
    );
    let order = cache.order(&order_id).unwrap().cloned();
    let before_order = serde_json::to_value(&order).unwrap();
    let before_source = serde_json::to_value(cache.position(&source_id).unwrap().cloned()).unwrap();
    let before_destination =
        serde_json::to_value(cache.position(&destination_id).unwrap().cloned()).unwrap();
    drop(cache);

    let supplied_id = match supplied_position {
        "source" => Some(source_id),
        "destination" => Some(destination_id),
        "absent" => None,
        "unrelated" => Some(PositionId::from("P-UNRELATED")),
        _ => unreachable!(),
    };

    let mut event = TestOrderEventStubs::filled(
        &order,
        &audusd_sim().into(),
        Some(TradeId::from("T-UNPROVEN")),
        supplied_id,
        Some(Price::from("1.00020")),
        Some(Quantity::from(10_000)),
        None,
        Some(Money::from("0.10 USD")),
        None,
        Some(AccountId::test_default()),
    );

    let OrderEventAny::Filled(fill) = &mut event else {
        unreachable!()
    };

    fill.position_id = supplied_id;
    execution_engine.process(&event);
    let cache = execution_engine.cache().borrow();
    assert_eq!(
        serde_json::to_value(cache.order(&order_id).unwrap().cloned()).unwrap(),
        before_order
    );
    assert_eq!(
        serde_json::to_value(cache.position(&source_id).unwrap().cloned()).unwrap(),
        before_source
    );
    assert_eq!(
        serde_json::to_value(cache.position(&destination_id).unwrap().cloned()).unwrap(),
        before_destination
    );
}

#[rstest]
fn test_replace_order_preserves_proven_hedging_flip_route(mut execution_engine: ExecutionEngine) {
    let (_, destination_id) = run_hedging_flip(&mut execution_engine);
    let snapshot_position_id = PositionId::new("P-STALE");
    let instrument = audusd_sim();
    process_filled_order(
        &mut execution_engine,
        TraderId::test_default(),
        StrategyId::test_default(),
        &instrument,
        "O-STALE",
        "V-STALE",
        "T-STALE",
        OrderSide::Buy,
        25_000,
        snapshot_position_id,
    );

    let client_order_id = ClientOrderId::new("O-DURABLE-FLIP");
    let mut cache = execution_engine.cache().borrow_mut();
    let mut replacement = cache.order_owned(&client_order_id).unwrap();
    assert!(cache.position_exists(&snapshot_position_id));
    assert_ne!(replacement.position_id(), Some(snapshot_position_id));
    replacement.set_position_id(Some(snapshot_position_id));

    cache.replace_order(&replacement).unwrap();

    let assert_route = |cache: &Cache| {
        assert_eq!(cache.position_id(&client_order_id), Some(&destination_id));
        assert_eq!(
            cache
                .position_for_order(&client_order_id)
                .map(|position| position.id),
            Some(destination_id),
        );
    };

    assert_route(&cache);
    cache.build_index();
    assert_route(&cache);
}

#[rstest]
#[case::source("source", 10_000, 75_000)]
#[case::destination("destination", 0, 35_000)]
fn test_hedging_flip_route_survives_other_orders(
    mut execution_engine: ExecutionEngine,
    #[case] reopen: &str,
    #[case] source_qty: u64,
    #[case] destination_qty: u64,
    #[values("source", "destination", "absent")] supplied_position: &str,
    #[values(false, true)] rebuild_index: bool,
) {
    let (source_id, destination_id) = run_hedging_flip(&mut execution_engine);
    let instrument = audusd_sim();
    let order_id = ClientOrderId::from("O-DURABLE-FLIP");

    let other_id = if reopen == "source" {
        source_id
    } else {
        destination_id
    };

    process_filled_order(
        &mut execution_engine,
        TraderId::test_default(),
        StrategyId::test_default(),
        &instrument,
        "O-OTHER-CLOSE",
        "V-OTHER-CLOSE",
        "T-OTHER-CLOSE",
        OrderSide::Buy,
        if reopen == "source" { 10_000 } else { 50_000 },
        other_id,
    );

    if reopen == "destination" {
        process_filled_order(
            &mut execution_engine,
            TraderId::test_default(),
            StrategyId::test_default(),
            &instrument,
            "O-OTHER-OPEN",
            "V-OTHER-OPEN",
            "T-OTHER-OPEN",
            OrderSide::Sell,
            10_000,
            destination_id,
        );
    }

    if rebuild_index {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.clear_index();
        cache.build_index();
    }

    let order = execution_engine
        .cache()
        .borrow()
        .order(&order_id)
        .unwrap()
        .cloned();

    let supplied_id = match supplied_position {
        "source" => Some(source_id),
        "destination" => Some(destination_id),
        _ => None,
    };

    let mut fill = TestOrderEventStubs::filled(
        &order,
        &instrument.clone().into(),
        Some(TradeId::from("T-AFTER-OTHER-ORDER")),
        supplied_id,
        Some(Price::from("1.00020")),
        Some(Quantity::from(25_000)),
        None,
        Some(Money::from("0.25 USD")),
        None,
        Some(AccountId::test_default()),
    );

    let OrderEventAny::Filled(event) = &mut fill else {
        unreachable!()
    };

    event.position_id = supplied_id;
    execution_engine.process(&fill);

    let cache = execution_engine.cache().borrow();
    assert_eq!(
        cache.order(&order_id).unwrap().filled_qty(),
        Quantity::from(175_000)
    );
    assert_eq!(
        cache.position(&source_id).unwrap().quantity,
        Quantity::from(source_qty)
    );
    assert_eq!(
        cache.position(&destination_id).unwrap().quantity,
        Quantity::from(destination_qty)
    );
    assert_eq!(cache.position_id(&order_id), Some(&destination_id));
    assert_eq!(
        cache.hedging_flip_position_ids(order_id).unwrap(),
        Some([source_id, destination_id])
    );
}

fn run_hedging_flip(execution_engine: &mut ExecutionEngine) -> (PositionId, PositionId) {
    let instrument = audusd_sim();
    let source_id = PositionId::from("P-DURABLE-SOURCE");
    execution_engine.register_oms_type(StrategyId::test_default(), OmsType::Hedging);
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();
    process_filled_order(
        execution_engine,
        TraderId::test_default(),
        StrategyId::test_default(),
        &instrument,
        "O-DURABLE-OPEN",
        "V-DURABLE-OPEN",
        "T-DURABLE-OPEN",
        OrderSide::Buy,
        100_000,
        source_id,
    );
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-DURABLE-FLIP"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(200_000))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, true)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(
        &order,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from("V-DURABLE-FLIP"),
    ));
    execution_engine.process(&TestOrderEventStubs::filled(
        &order,
        &instrument.into(),
        Some(TradeId::from("T-DURABLE-FLIP")),
        Some(source_id),
        Some(Price::from("1.00010")),
        Some(Quantity::from(150_000)),
        None,
        Some(Money::from("1.50 USD")),
        None,
        Some(AccountId::test_default()),
    ));
    let destination_id = *execution_engine
        .cache()
        .borrow()
        .position_id(&order.client_order_id())
        .unwrap();
    (source_id, destination_id)
}

#[expect(clippy::too_many_arguments)]
fn process_filled_order(
    execution_engine: &mut ExecutionEngine,
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument: &CurrencyPair,
    client_order_id: &str,
    venue_order_id: &str,
    trade_id: &str,
    side: OrderSide,
    quantity: u64,
    position_id: PositionId,
) {
    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from(client_order_id))
        .side(side)
        .quantity(Quantity::from(quantity))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(
        &order,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from(venue_order_id),
    ));

    let instrument_any: InstrumentAny = instrument.clone().into();
    let cached_order = cached_order_or(execution_engine, &order);
    execution_engine.process(&TestOrderEventStubs::filled(
        &cached_order,
        &instrument_any,
        Some(TradeId::new(trade_id)),
        Some(position_id),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    ));
}

#[rstest]
fn test_snapshot_anchorer_runs_on_netting_flip(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let position_id = PositionId::new(format!("{}-{strategy_id}", instrument.id));
    setup_netting_snapshot_engine(&mut execution_engine, &instrument);

    process_filled_order(
        &mut execution_engine,
        trader_id,
        strategy_id,
        &instrument,
        "O-ANCHOR-FLIP-1",
        "V-ANCHOR-FLIP-1",
        "T-ANCHOR-FLIP-1",
        OrderSide::Buy,
        100_000,
        position_id,
    );

    let anchors = Rc::new(RefCell::new(Vec::<CacheSnapshotRef>::new()));
    let anchors_for_cb = Rc::clone(&anchors);
    execution_engine.set_snapshot_anchorer(Some(Rc::new(move |snapshot_ref| {
        anchors_for_cb.borrow_mut().push(snapshot_ref);
        Ok(())
    })));

    process_filled_order(
        &mut execution_engine,
        trader_id,
        strategy_id,
        &instrument,
        "O-ANCHOR-FLIP-2",
        "V-ANCHOR-FLIP-2",
        "T-ANCHOR-FLIP-2",
        OrderSide::Sell,
        150_000,
        position_id,
    );

    let cache = execution_engine.cache().borrow();
    let frames = cache
        .position_snapshot_bytes(&position_id)
        .expect("position snapshot");
    let anchors = anchors.borrow();
    let position = cache.position(&position_id).expect("position");

    assert_eq!(anchors.len(), 1);
    assert_eq!(
        anchors[0].blob_ref,
        format!("cache://position-snapshots/{}/0", position_id.as_str()),
    );
    assert_eq!(anchors[0].blob.as_ref(), frames[0].as_slice());
    assert_eq!(position.side, PositionSide::Short);
    assert!(!position.is_closed());
}

#[rstest]
fn test_snapshot_anchorer_error_does_not_stop_netting_reopen(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let position_id = PositionId::new(format!("{}-{strategy_id}", instrument.id));
    setup_netting_snapshot_engine(&mut execution_engine, &instrument);

    process_filled_order(
        &mut execution_engine,
        trader_id,
        strategy_id,
        &instrument,
        "O-ANCHOR-REOPEN-1",
        "V-ANCHOR-REOPEN-1",
        "T-ANCHOR-REOPEN-1",
        OrderSide::Buy,
        100_000,
        position_id,
    );
    process_filled_order(
        &mut execution_engine,
        trader_id,
        strategy_id,
        &instrument,
        "O-ANCHOR-REOPEN-2",
        "V-ANCHOR-REOPEN-2",
        "T-ANCHOR-REOPEN-2",
        OrderSide::Sell,
        100_000,
        position_id,
    );

    let anchors = Rc::new(RefCell::new(Vec::<CacheSnapshotRef>::new()));
    let anchors_for_cb = Rc::clone(&anchors);
    execution_engine.set_snapshot_anchorer(Some(Rc::new(move |snapshot_ref| {
        anchors_for_cb.borrow_mut().push(snapshot_ref);
        Err(anyhow::anyhow!("anchor write failed"))
    })));

    process_filled_order(
        &mut execution_engine,
        trader_id,
        strategy_id,
        &instrument,
        "O-ANCHOR-REOPEN-3",
        "V-ANCHOR-REOPEN-3",
        "T-ANCHOR-REOPEN-3",
        OrderSide::Buy,
        50_000,
        position_id,
    );

    let cache = execution_engine.cache().borrow();
    let frames = cache
        .position_snapshot_bytes(&position_id)
        .expect("position snapshot");
    let anchors = anchors.borrow();
    let position = cache.position(&position_id).expect("position");

    assert_eq!(anchors.len(), 1);
    assert_eq!(
        anchors[0].blob_ref,
        format!("cache://position-snapshots/{}/0", position_id.as_str()),
    );
    assert_eq!(anchors[0].blob.as_ref(), frames[0].as_slice());
    assert_eq!(position.side, PositionSide::Long);
    assert!(!position.is_closed());
}

fn create_order_status_report(
    client_order_id: Option<ClientOrderId>,
    venue_order_id: VenueOrderId,
    instrument_id: InstrumentId,
    status: OrderStatus,
    quantity: Quantity,
    filled_qty: Quantity,
) -> OrderStatusReport {
    OrderStatusReport::new(
        AccountId::test_default(),
        instrument_id,
        client_order_id,
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        status,
        quantity,
        filled_qty,
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_price(Price::from("1.00000"))
}

#[derive(Clone, Copy)]
enum ReportAfterPurge {
    Status,
    Fill,
    Bundle,
}

#[rstest]
#[case::canceled(30_000, false, false, ReportAfterPurge::Status)]
#[case::filled(100_000, false, false, ReportAfterPurge::Status)]
#[case::positions_reload(30_000, true, false, ReportAfterPurge::Status)]
#[case::standalone_fill(30_000, false, false, ReportAfterPurge::Fill)]
#[case::bundled_fill(30_000, false, false, ReportAfterPurge::Bundle)]
#[case::authoritative_fill(30_000, false, true, ReportAfterPurge::Bundle)]
fn test_reconcile_order_reports_after_purge(
    mut execution_engine: ExecutionEngine,
    #[case] prior_qty: u64,
    #[case] reload_positions: bool,
    #[case] authoritative: bool,
    #[case] report_type: ReportAfterPurge,
) {
    let (database, persistence) = FailNthAddOrderDatabase::create();
    execution_engine
        .cache()
        .borrow_mut()
        .set_database(Box::new(database));

    if authoritative {
        execution_engine
            .register_client(Box::new(LifecycleExecutionClient {
                client_id: ClientId::from("STUB"),
                error_message: None,
                calls: Rc::new(RefCell::new(Vec::new())),
                connected: true,
                requires_authoritative_fills: true,
            }))
            .unwrap();
    }

    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let venue_order_id = order.venue_order_id().unwrap();
    let account_id = order.account_id().unwrap();
    let mut fill = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-BEFORE-PURGE"),
        Quantity::from(prior_qty),
        Price::from("1.00000"),
    );
    fill.commission = Money::from("0.10 USD");
    execution_engine.reconcile_fill_report(&fill);
    if prior_qty < 100_000 {
        execution_engine.process(&TestOrderEventStubs::canceled(
            &order,
            account_id,
            Some(venue_order_id),
        ));
    }

    let (position_id, original) = {
        let mut cache = execution_engine.cache().borrow_mut();
        let position_id = *cache.position_id(&client_order_id).unwrap();
        let original = cache.order_owned(&client_order_id).unwrap();
        let position = cache.position_owned(&position_id).unwrap();
        assert_eq!(position.quantity, Quantity::from(prior_qty));

        cache
            .purge_closed_orders(UnixNanos::from(u64::MAX), 0, false)
            .unwrap();
        assert!(!cache.order_exists(&client_order_id));
        assert_eq!(cache.client_order_id(&venue_order_id), None);

        if reload_positions {
            persistence.set_positions([position]);
            futures::executor::block_on(cache.cache_positions()).unwrap();
        }

        (position_id, original)
    };

    let mut report = create_order_status_report(
        None,
        venue_order_id,
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    )
    .with_avg_px(Decimal::ONE);
    report.order_type = order.order_type();
    report.time_in_force = order.time_in_force();

    let creates_before_reports = persistence.add_order_calls();
    let mut duplicate = fill;
    duplicate.client_order_id = None;
    let mut late_fill = duplicate.clone();
    late_fill.trade_id = TradeId::from("T-AFTER-PURGE");
    late_fill.last_qty = Quantity::from(100_000 - prior_qty);
    late_fill.commission = Money::from("0.20 USD");

    let original_trade_id = duplicate.trade_id;
    let late_trade_id = late_fill.trade_id;

    let reports = match report_type {
        ReportAfterPurge::Status => {
            let mut reports = vec![ExecutionReport::Order(Box::new(report.clone()))];

            if original.is_canceled() {
                let mut cancel = report;
                cancel.order_status = OrderStatus::Canceled;
                cancel.filled_qty = original.filled_qty();
                reports.push(ExecutionReport::Order(Box::new(cancel)));
            }

            reports
        }
        ReportAfterPurge::Fill => vec![
            ExecutionReport::Fill(Box::new(duplicate)),
            ExecutionReport::Fill(Box::new(late_fill)),
        ],
        ReportAfterPurge::Bundle => {
            let mut stale = report;
            stale.order_status = OrderStatus::Canceled;
            stale.filled_qty = Quantity::from(0);
            vec![ExecutionReport::OrderWithFills(
                Box::new(stale),
                vec![duplicate, late_fill],
            )]
        }
    };

    for _ in 0..2 {
        for report in &reports {
            execution_engine.reconcile_execution_report(report);
        }
    }

    let late_applied = !matches!(report_type, ReportAfterPurge::Status);
    let (expected_status, expected_qty, expected_commission, expected_trades) = if late_applied {
        (
            OrderStatus::Filled,
            Quantity::from(100_000),
            Money::from("0.30 USD"),
            vec![&original_trade_id, &late_trade_id],
        )
    } else {
        (
            original.status(),
            Quantity::from(prior_qty),
            Money::from("0.10 USD"),
            vec![&original_trade_id],
        )
    };

    let cache = execution_engine.cache().borrow();
    let restored = cache.order(&client_order_id).unwrap();
    let position = cache.position(&position_id).unwrap();

    assert_eq!(restored.strategy_id(), original.strategy_id());
    assert_eq!(restored.status(), expected_status);
    assert_eq!(restored.filled_qty(), expected_qty);
    assert_eq!(
        restored.commissions().get(&Currency::USD()),
        Some(&expected_commission)
    );
    assert_eq!(
        serde_json::to_value(&restored.events()[..original.events().len()]).unwrap(),
        serde_json::to_value(original.events()).unwrap(),
    );
    assert_eq!(restored.trade_ids(), expected_trades);
    assert_eq!(position.quantity, expected_qty);
    assert_eq!(
        position.commissions.get(&Currency::USD()),
        Some(&expected_commission)
    );
    assert_eq!(position.event_count(), 1 + usize::from(late_applied));
    assert_eq!(
        cache.client_order_id(&venue_order_id),
        Some(&client_order_id)
    );
    assert_eq!(
        cache.client_id(&client_order_id),
        Some(&ClientId::from("STUB"))
    );
    assert_eq!(cache.position_id(&client_order_id), Some(&position_id));

    let persisted = persistence.order_events();

    assert_eq!(persistence.add_order_calls(), creates_before_reports);

    let mut replay_events = vec![OrderEventAny::Initialized(original.init_event().clone())];

    assert_eq!(
        persisted.len(),
        original.events().len() - 1 + usize::from(late_applied),
    );
    replay_events.extend_from_slice(&persisted);
    let replayed = OrderAny::from_events(replay_events).unwrap();
    assert_eq!(replayed.status(), restored.status());
    assert_eq!(replayed.filled_qty(), restored.filled_qty());
    assert_eq!(replayed.trade_ids(), restored.trade_ids());
}

#[rstest]
fn test_reconcile_defers_late_fill_after_database_purge_request(
    mut execution_engine: ExecutionEngine,
) {
    let (database, persistence) = FailNthAddOrderDatabase::create();
    execution_engine
        .cache()
        .borrow_mut()
        .set_database(Box::new(database));
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let venue_order_id = order.venue_order_id().unwrap();
    let canceled =
        TestOrderEventStubs::canceled(&order, order.account_id().unwrap(), Some(venue_order_id));
    execution_engine.process(&canceled);
    let original_events = persistence.order_events();
    let original_writes = persistence.add_order_calls();

    execution_engine
        .cache()
        .borrow_mut()
        .purge_order(client_order_id, true)
        .unwrap();
    let late_fill = create_fill_report(
        instrument.id(),
        None,
        venue_order_id,
        TradeId::from("T-AFTER-DATABASE-PURGE"),
        order.quantity(),
        Price::from("1.00000"),
    );
    let report = ExecutionReport::Fill(Box::new(late_fill));
    execution_engine.reconcile_execution_report(&report);

    let cache = execution_engine.cache().borrow();
    assert!(!cache.order_exists(&client_order_id));
    assert_eq!(cache.client_order_id(&venue_order_id), None);
    assert!(cache.positions(None, None, None, None, None).is_empty());
    assert_eq!(persistence.deleted_orders(), vec![client_order_id]);
    assert_eq!(persistence.add_order_calls(), original_writes);
    assert_eq!(
        serde_json::to_value(persistence.order_events()).unwrap(),
        serde_json::to_value(original_events).unwrap(),
    );
}

#[rstest]
#[case::by_client_id(true)]
#[case::by_venue_id(false)]
fn test_reconcile_defers_purged_order_while_venue_id_has_another_owner(
    mut execution_engine: ExecutionEngine,
    #[case] report_with_client_id: bool,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let venue_order_id = order.venue_order_id().unwrap();
    let account_id = order.account_id().unwrap();
    let other_account_id = AccountId::from("SIM-002");
    let other_client_order_id = ClientOrderId::from("O-REUSED-VENUE-ID");
    let mut other = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(other_client_order_id)
        .quantity(order.quantity())
        .build();

    let canceled = TestOrderEventStubs::canceled(&order, account_id, Some(venue_order_id));
    execution_engine.process(&canceled);

    let submitted = TestOrderEventStubs::submitted(&other, other_account_id);
    other.apply(submitted).unwrap();
    let accepted = TestOrderEventStubs::accepted(&other, other_account_id, venue_order_id);
    other.apply(accepted).unwrap();

    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.purge_order(client_order_id, false).unwrap();
        cache.add_order(other.clone(), None, None, false).unwrap();
    }

    let fill = create_fill_report_with_account(
        account_id,
        instrument.id(),
        report_with_client_id.then_some(client_order_id),
        venue_order_id,
        TradeId::from("T-LATE-COLLISION"),
        order.quantity(),
        Price::from("1.00000"),
    );
    let report = ExecutionReport::Fill(Box::new(fill.clone()));
    execution_engine.reconcile_execution_report(&report);

    {
        let mut cache = execution_engine.cache().borrow_mut();
        assert!(!cache.order_exists(&client_order_id));
        assert_eq!(
            cache.client_order_id(&venue_order_id),
            Some(&other_client_order_id)
        );
        assert_eq!(
            cache.order(&other_client_order_id).unwrap().status(),
            OrderStatus::Accepted
        );
        assert_eq!(
            cache.order(&other_client_order_id).unwrap().filled_qty(),
            Quantity::from(0)
        );

        let canceled =
            TestOrderEventStubs::canceled(&other, other_account_id, Some(venue_order_id));
        cache.update_order(&canceled).unwrap();
        cache.purge_order(other_client_order_id, false).unwrap();
    }

    execution_engine.reconcile_execution_report(&report);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    let position = cache.position_for_order(&client_order_id).unwrap();
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.trade_ids(), vec![&fill.trade_id]);
    assert_eq!(position.account_id, account_id);
    assert_eq!(position.quantity, fill.last_qty);
    assert_eq!(
        cache.client_order_id(&venue_order_id),
        Some(&client_order_id)
    );
}

#[rstest]
fn test_reconcile_rejected_order_without_venue_id_preserves_persisted_history(
    mut execution_engine: ExecutionEngine,
) {
    let (database, persistence) = FailNthAddOrderDatabase::create();
    execution_engine
        .cache()
        .borrow_mut()
        .set_database(Box::new(database));
    let (instrument, order) = prepare_initialized_market_order_with_account(
        &execution_engine,
        CashAccount::default().into(),
    );
    let account_id = AccountId::test_default();
    let client_order_id = order.client_order_id();
    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    execution_engine.process(&submitted);
    let rejection = build_order_rejected(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        client_order_id,
        account_id,
    );
    execution_engine.process(&OrderEventAny::Rejected(rejection));

    let history = persistence.order_events();
    let writes = persistence.add_order_calls();
    let mut cache = execution_engine.cache().borrow_mut();
    assert_eq!(
        cache.order(&client_order_id).unwrap().venue_order_id(),
        None
    );
    cache.purge_order(client_order_id, false).unwrap();
    drop(cache);

    let mut report = create_order_status_report(
        Some(client_order_id),
        VenueOrderId::from("V-REJECTED-REPORT"),
        instrument.id(),
        OrderStatus::Rejected,
        order.quantity(),
        Quantity::from(0),
    );
    report.order_type = order.order_type();
    execution_engine.reconcile_order_status_report(&report);
    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let rejected = cache.order(&client_order_id).unwrap();
    assert_eq!(rejected.status(), OrderStatus::Rejected);
    assert_eq!(rejected.venue_order_id(), None);
    assert_eq!(persistence.add_order_calls(), writes);
    assert_eq!(
        serde_json::to_value(persistence.order_events()).unwrap(),
        serde_json::to_value(history).unwrap(),
    );
}

#[rstest]
fn test_reconcile_rejected_external_order_reserves_its_synthetic_client_id(
    mut execution_engine: ExecutionEngine,
) {
    let (database, persistence) = FailNthAddOrderDatabase::create();
    let instrument = audusd_sim();
    let instrument_id = instrument.id();
    let venue_order_id = VenueOrderId::from("V-EXTERNAL-REJECTED");
    let client_order_id = ClientOrderId::from(venue_order_id.as_str());

    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.set_database(Box::new(database));
        cache.add_instrument(instrument.into()).unwrap();
    }

    let report = create_order_status_report(
        None,
        venue_order_id,
        instrument_id,
        OrderStatus::Rejected,
        Quantity::from(100_000),
        Quantity::from(0),
    );
    execution_engine.reconcile_order_status_report(&report);

    let original_events = persistence.order_events();
    let original_writes = persistence.add_order_calls();

    {
        let mut cache = execution_engine.cache().borrow_mut();
        let rejected = cache.order_owned(&client_order_id).unwrap();
        assert_eq!(rejected.status(), OrderStatus::Rejected);
        assert_eq!(rejected.account_id(), None);
        cache.purge_order(client_order_id, false).unwrap();
    }

    let mut other_account_report = report.clone();
    other_account_report.account_id = AccountId::from("SIM-002");
    execution_engine.reconcile_order_status_report(&other_account_report);
    assert!(
        !execution_engine
            .cache()
            .borrow()
            .order_exists(&client_order_id)
    );

    execution_engine.reconcile_order_status_report(&report);
    let cache = execution_engine.cache().borrow();
    let restored = cache.order(&client_order_id).unwrap();
    assert_eq!(restored.status(), OrderStatus::Rejected);
    assert_eq!(
        cache.client_order_id(&venue_order_id),
        Some(&client_order_id)
    );
    assert_eq!(persistence.add_order_calls(), original_writes);
    assert_eq!(
        serde_json::to_value(persistence.order_events()).unwrap(),
        serde_json::to_value(original_events).unwrap(),
    );
}

#[rstest]
fn test_reconcile_fill_fallback_defers_to_purged_venue_owner(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    let instrument_id = instrument.id();
    let local_account = AccountId::test_default();
    let venue_order_id = VenueOrderId::from("42");
    let fallback = ClientOrderId::from(venue_order_id.as_str());
    let quantity = Quantity::from(100_000);
    let mut local = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .client_order_id(fallback)
        .quantity(quantity)
        .build();
    local
        .apply(TestOrderEventStubs::submitted(&local, local_account))
        .unwrap();
    local
        .apply(TestOrderEventStubs::canceled(&local, local_account, None))
        .unwrap();
    assert_eq!(local.venue_order_id(), None);

    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.add_account(CashAccount::default().into()).unwrap();
        cache.add_instrument(instrument.into()).unwrap();
        cache.add_order(local, None, None, false).unwrap();
        cache.purge_order(fallback, false).unwrap();
    }

    let mut external = create_order_status_report(
        None,
        venue_order_id,
        instrument_id,
        OrderStatus::Rejected,
        quantity,
        Quantity::from(0),
    );
    external.account_id = AccountId::from("SIM-002");
    execution_engine.reconcile_order_status_report(&external);

    let external_cloid = {
        let mut cache = execution_engine.cache().borrow_mut();
        let id = *cache.client_order_id(&venue_order_id).unwrap();
        assert_ne!(id, fallback);
        cache.purge_order(id, false).unwrap();
        id
    };

    let fill = create_fill_report_with_account(
        local_account,
        instrument_id,
        Some(fallback),
        venue_order_id,
        TradeId::from("T-PURGED-VENUE-FALLBACK"),
        quantity,
        Price::from("1.00000"),
    );
    execution_engine.reconcile_fill_report(&fill);

    {
        let cache = execution_engine.cache().borrow();
        assert!(!cache.order_exists(&fallback));
        assert!(cache.position_for_order(&fallback).is_none());
        assert_eq!(cache.client_order_id(&venue_order_id), None);
    }

    execution_engine.reconcile_order_status_report(&external);
    let cache = execution_engine.cache().borrow();
    let restored = cache.order(&external_cloid).unwrap();
    assert_eq!(
        cache.client_order_id(&venue_order_id),
        Some(&external_cloid)
    );
    assert_eq!(restored.status(), OrderStatus::Rejected);
    assert_eq!(restored.filled_qty(), Quantity::from(0));
    assert!(restored.trade_ids().is_empty());
}

#[rstest]
fn test_reconcile_void_restores_purged_order_without_instrument(
    mut execution_engine: ExecutionEngine,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let account_id = order.account_id().unwrap();
    let venue_order_id = order.venue_order_id().unwrap();
    let trade_id = TradeId::from("T-VOID-WITHOUT-INSTRUMENT");
    let commission = Money::from("0.10 USD");
    let fill = build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        client_order_id,
        venue_order_id,
        account_id,
        trade_id,
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::from("1.00000"),
        instrument.quote_currency(),
        LiquiditySide::Taker,
        None,
        Some(commission),
    );

    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.update_order(&OrderEventAny::Filled(fill)).unwrap();
        cache.purge_order(client_order_id, false).unwrap();
        cache.purge_instrument(instrument.id());
        assert!(cache.instrument(&instrument.id()).is_none());
    }

    let report = create_order_status_report(
        None,
        venue_order_id,
        instrument.id(),
        OrderStatus::Voided,
        order.quantity(),
        Quantity::from(0),
    );
    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let corrected = cache.order(&client_order_id).unwrap();
    assert_eq!(corrected.status(), OrderStatus::Voided);
    assert_eq!(corrected.filled_qty(), Quantity::from(0));
    assert_eq!(corrected.voided_qty(), order.quantity());
    assert!(matches!(
        corrected.last_event(),
        OrderEventAny::FillVoided(voided)
            if voided.trade_id == trade_id && voided.commission_voided == Some(commission)
    ));
}

#[rstest]
#[case::single_account(false, false)]
#[case::shared_netting_position(true, false)]
#[case::archived_shared_netting_position(true, true)]
fn test_reconcile_defers_purged_order_identified_only_by_position_history(
    mut execution_engine: ExecutionEngine,
    #[case] shared_netting_position: bool,
    #[case] reopen: bool,
) {
    let (database, persistence) = FailNthAddOrderDatabase::create();
    let instrument = audusd_sim();
    let mut position = stub_position_long(instrument.clone());
    let mut fill = position.last_event().unwrap();
    let opening_fill = fill.clone();
    let other_account = AccountId::from("SIM-002");

    if shared_netting_position {
        fill.event_id = UUID4::new();
        fill.account_id = other_account;
        fill.client_order_id = ClientOrderId::from("O-SHARED-NETTING");
        fill.venue_order_id = VenueOrderId::from("V-SHARED-NETTING");
        fill.trade_id = TradeId::from("T-SHARED-NETTING");
        position.try_apply(&fill).unwrap();
    }

    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.set_database(Box::new(database));
        let instrument = InstrumentAny::from(instrument);
        cache.add_instrument(instrument.clone()).unwrap();

        if reopen {
            let mut closing_fill = opening_fill.clone();
            closing_fill.event_id = UUID4::new();
            closing_fill.client_order_id = ClientOrderId::from("O-ARCHIVE-CLOSE");
            closing_fill.venue_order_id = VenueOrderId::from("V-ARCHIVE-CLOSE");
            closing_fill.trade_id = TradeId::from("T-ARCHIVE-CLOSE");
            closing_fill.order_side = OrderSide::Sell;
            closing_fill.last_qty = position.quantity;
            position.try_apply(&closing_fill).unwrap();
            assert!(position.is_closed());
            cache.snapshot_position(&position).unwrap();
            position = Position::new(&instrument, opening_fill);
            assert_eq!(cache.position_snapshot_count(&position.id), 1);
        }

        cache
            .add_position_without_order(&position, OmsType::Netting)
            .unwrap();
    }

    let mut report = create_order_status_report(
        None,
        fill.venue_order_id,
        fill.instrument_id,
        OrderStatus::Filled,
        fill.last_qty,
        fill.last_qty,
    )
    .with_avg_px(Decimal::ONE);
    report.account_id = fill.account_id;
    let mut duplicate = create_fill_report(
        fill.instrument_id,
        None,
        fill.venue_order_id,
        fill.trade_id,
        fill.last_qty,
        fill.last_px,
    );
    duplicate.account_id = fill.account_id;

    execution_engine.reconcile_order_status_report(&report);
    execution_engine.reconcile_fill_report(&duplicate);
    execution_engine.reconcile_order_with_fills(&report, &[duplicate]);

    {
        let cache = execution_engine.cache().borrow();
        assert_eq!(cache.client_order_id(&fill.venue_order_id), None);
        assert_eq!(
            serde_json::to_value(&*cache.position(&position.id).unwrap()).unwrap(),
            serde_json::to_value(&position).unwrap()
        );
        assert_eq!(persistence.add_order_calls(), 0);
        assert!(persistence.order_events().is_empty());
    }

    report.account_id = if shared_netting_position {
        position.account_id
    } else {
        other_account
    };

    report.order_status = OrderStatus::Accepted;
    report.filled_qty = Quantity::zero(fill.last_qty.precision);
    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let external_id = cache.client_order_id(&fill.venue_order_id).unwrap();
    let external = cache.order(external_id).unwrap();
    assert_eq!(external.account_id(), Some(report.account_id));
    assert_eq!(external.status(), OrderStatus::Accepted);
}

#[rstest]
fn test_reconcile_does_not_reconstruct_order_from_position_without_instrument(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    let mut position = stub_position_long(instrument.clone());
    let fill = position.last_event().unwrap();
    let mut close = fill.clone();
    close.client_order_id = ClientOrderId::from("O-CLOSE-RETAINED");
    close.venue_order_id = VenueOrderId::from("V-CLOSE-RETAINED");
    close.trade_id = TradeId::from("T-CLOSE-RETAINED");
    close.event_id = UUID4::new();
    close.order_side = OrderSide::Sell;
    position.try_apply(&close).unwrap();

    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.add_instrument(instrument.into()).unwrap();
        cache
            .add_position_without_order(&position, OmsType::Netting)
            .unwrap();
        cache.purge_instrument(fill.instrument_id);
        assert!(cache.instrument(&fill.instrument_id).is_none());
    }

    let mut report = create_order_status_report(
        None,
        fill.venue_order_id,
        fill.instrument_id,
        OrderStatus::Filled,
        fill.last_qty,
        fill.last_qty,
    );
    report.account_id = fill.account_id;
    report.order_type = OrderType::Market;
    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    assert_eq!(cache.client_order_id(&fill.venue_order_id), None);
    assert_eq!(
        serde_json::to_value(&*cache.position(&position.id).unwrap()).unwrap(),
        serde_json::to_value(&position).unwrap()
    );
}

#[rstest]
fn test_reconcile_order_status_report_order_not_in_cache(mut execution_engine: ExecutionEngine) {
    let report = create_order_status_report(
        Some(ClientOrderId::from("O-MISSING")),
        VenueOrderId::from("V-001"),
        audusd_sim().id(),
        OrderStatus::Accepted,
        Quantity::from(100_000),
        Quantity::from(0),
    );

    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    assert!(!cache.order_exists(&ClientOrderId::from("O-MISSING")));
}

#[rstest]
fn test_reconcile_order_status_report_external_order_stamps_client_origin(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();
    let client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine.register_client(Box::new(client)).unwrap();

    let client_order_id = ClientOrderId::from("O-EXTERNAL-ORIGIN");
    let report = create_order_status_report(
        Some(client_order_id),
        VenueOrderId::from("V-EXTERNAL-ORIGIN"),
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(100_000),
        Quantity::from(0),
    );

    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    assert!(cache.order_exists(&client_order_id));
    let expected_client_id = ClientId::from("STUB");
    assert_eq!(cache.client_id(&client_order_id), Some(&expected_client_id));
}

#[rstest]
fn test_reconcile_order_status_report_external_order_without_matching_client_keeps_origin_free(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let client_order_id = ClientOrderId::from("O-EXTERNAL-NO-ORIGIN");
    let report = create_order_status_report(
        Some(client_order_id),
        VenueOrderId::from("V-EXTERNAL-NO-ORIGIN"),
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(100_000),
        Quantity::from(0),
    );

    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    assert!(cache.order_exists(&client_order_id));
    assert!(cache.client_id(&client_order_id).is_none());
}

#[rstest]
fn test_reconcile_order_status_report_external_order_keeps_init_reconciliation(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let client_order_id = ClientOrderId::from("O-EXTERNAL-RECON");
    let report = create_order_status_report(
        Some(client_order_id),
        VenueOrderId::from("V-EXTERNAL-RECON"),
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(100_000),
        Quantity::from(0),
    );

    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert!(order.init_event().reconciliation);
}

#[rstest]
fn test_reconcile_order_status_report_external_order_ambiguous_client_keeps_origin_free(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();
    execution_engine
        .register_client(Box::new(
            StubExecutionClient::new(
                ClientId::from("STUB"),
                AccountId::test_default(),
                Venue::test_default(),
                OmsType::Netting,
                None,
            )
            .with_handles_all_order_venues(),
        ))
        .unwrap();
    execution_engine
        .register_client(Box::new(
            StubExecutionClient::new(
                ClientId::from("ROUTING"),
                AccountId::test_default(),
                Venue::from("OTHER"),
                OmsType::Netting,
                None,
            )
            .with_handles_all_order_venues(),
        ))
        .unwrap();

    let client_order_id = ClientOrderId::from("O-EXTERNAL-AMBIGUOUS");
    let report = create_order_status_report(
        Some(client_order_id),
        VenueOrderId::from("V-EXTERNAL-AMBIGUOUS"),
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(100_000),
        Quantity::from(0),
    );

    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    assert!(cache.order_exists(&client_order_id));
    assert!(cache.client_id(&client_order_id).is_none());
}

#[rstest]
fn test_reconcile_order_status_report_external_order_account_mismatch_keeps_origin_free(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();
    // Client handles the report venue but serves a different account.
    execution_engine
        .register_client(Box::new(StubExecutionClient::new(
            ClientId::from("STUB"),
            AccountId::from("OTHER-ACCOUNT"),
            Venue::test_default(),
            OmsType::Netting,
            None,
        )))
        .unwrap();

    let client_order_id = ClientOrderId::from("O-EXTERNAL-ACCOUNT-MISMATCH");
    let report = create_order_status_report(
        Some(client_order_id),
        VenueOrderId::from("V-EXTERNAL-ACCOUNT-MISMATCH"),
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(100_000),
        Quantity::from(0),
    );

    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    assert!(cache.order_exists(&client_order_id));
    assert!(cache.client_id(&client_order_id).is_none());
}

#[rstest]
fn test_reconcile_order_status_report_external_order_registers_with_source_client(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();
    // The venue router owns the SIM route while the account-matched source
    // client handles its orders from another client venue.
    let venue_router = StubExecutionClient::new(
        ClientId::from("VENUE-ROUTER"),
        AccountId::from("ROUTER-ACCOUNT"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    let venue_router_registrations = venue_router.registered_external_order_ids();
    let source = StubExecutionClient::new(
        ClientId::from("SOURCE"),
        AccountId::test_default(),
        Venue::from("OTHER"),
        OmsType::Netting,
        None,
    )
    .with_handles_all_order_venues();
    let source_registrations = source.registered_external_order_ids();
    execution_engine
        .register_client(Box::new(venue_router))
        .unwrap();
    execution_engine.register_client(Box::new(source)).unwrap();

    let client_order_id = ClientOrderId::from("O-EXTERNAL-SOURCE-ROUTE");
    let report = create_order_status_report(
        Some(client_order_id),
        VenueOrderId::from("V-EXTERNAL-SOURCE-ROUTE"),
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(100_000),
        Quantity::from(0),
    );

    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    assert!(cache.order_exists(&client_order_id));
    let expected_client_id = ClientId::from("SOURCE");
    assert_eq!(cache.client_id(&client_order_id), Some(&expected_client_id));
    drop(cache);
    assert_eq!(source_registrations.borrow().as_slice(), &[client_order_id]);
    assert!(venue_router_registrations.borrow().is_empty());
}

#[rstest]
fn test_reconcile_order_status_report_generates_canceled_event(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    let client_order_id = order.client_order_id();
    let venue_order_id = VenueOrderId::from("V-001");
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, true)
        .unwrap();
    let submitted = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&submitted);
    let accepted = TestOrderEventStubs::accepted(&order, AccountId::test_default(), venue_order_id);
    execution_engine.process(&accepted);

    let report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Canceled,
        Quantity::from(100_000),
        Quantity::from(0),
    );
    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.status(), OrderStatus::Canceled);
}

#[rstest]
fn test_reconcile_order_status_report_no_event_when_in_sync(mut execution_engine: ExecutionEngine) {
    let instrument = audusd_sim();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    let client_order_id = order.client_order_id();
    let venue_order_id = VenueOrderId::from("V-001");
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, true)
        .unwrap();
    let submitted = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&submitted);
    let accepted = TestOrderEventStubs::accepted(&order, AccountId::test_default(), venue_order_id);
    execution_engine.process(&accepted);
    let event_count_before = execution_engine
        .cache()
        .borrow()
        .order(&client_order_id)
        .unwrap()
        .event_count();

    let report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(100_000),
        Quantity::from(0),
    );
    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.status(), OrderStatus::Accepted);
    assert_eq!(order.event_count(), event_count_before);
    assert_eq!(order.last_event(), &accepted);
}

#[rstest]
fn test_reconcile_order_status_report_does_not_void_on_lower_working_snapshot(
    mut execution_engine: ExecutionEngine,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let venue_order_id = VenueOrderId::from("V-001");
    execution_engine.process(&OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        client_order_id,
        venue_order_id,
        AccountId::test_default(),
        TradeId::from("T-STALE-STATUS"),
        order.order_side(),
        order.order_type(),
        Quantity::from(60_000),
        Price::from("1.00000"),
        instrument.quote_currency(),
        LiquiditySide::Taker,
        None,
        None,
    )));
    let position_id = *execution_engine
        .cache()
        .borrow()
        .position_ids(None, None, None, None)
        .iter()
        .next()
        .expect("fill should open a position");
    let report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::PartiallyFilled,
        Quantity::from(100_000),
        Quantity::from(50_000),
    );

    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    assert_eq!(
        cache.order(&client_order_id).unwrap().filled_qty(),
        Quantity::from(60_000)
    );
    assert_eq!(
        cache.position(&position_id).unwrap().quantity,
        Quantity::from(60_000)
    );
}

#[rstest]
fn test_reconcile_order_status_report_finds_order_by_venue_order_id(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    let client_order_id = order.client_order_id();
    let venue_order_id = VenueOrderId::from("V-001");
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, true)
        .unwrap();
    let submitted = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&submitted);
    let accepted = TestOrderEventStubs::accepted(&order, AccountId::test_default(), venue_order_id);
    execution_engine.process(&accepted);

    let report = create_order_status_report(
        None,
        venue_order_id,
        instrument.id(),
        OrderStatus::Canceled,
        Quantity::from(100_000),
        Quantity::from(0),
    );
    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.status(), OrderStatus::Canceled);
}

fn create_fill_report(
    instrument_id: InstrumentId,
    client_order_id: Option<ClientOrderId>,
    venue_order_id: VenueOrderId,
    trade_id: TradeId,
    last_qty: Quantity,
    last_px: Price,
) -> FillReport {
    create_fill_report_with_account(
        AccountId::test_default(),
        instrument_id,
        client_order_id,
        venue_order_id,
        trade_id,
        last_qty,
        last_px,
    )
}

fn create_fill_report_with_account(
    account_id: AccountId,
    instrument_id: InstrumentId,
    client_order_id: Option<ClientOrderId>,
    venue_order_id: VenueOrderId,
    trade_id: TradeId,
    last_qty: Quantity,
    last_px: Price,
) -> FillReport {
    FillReport::new(
        account_id,
        instrument_id,
        venue_order_id,
        trade_id,
        OrderSide::Buy,
        last_qty,
        last_px,
        Money::new(0.10, Currency::USD()),
        LiquiditySide::Taker,
        client_order_id,
        None,
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
}

fn cash_account_for(account_id: AccountId) -> CashAccount {
    let state = AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from("1000000 USD"),
            Money::from("0 USD"),
            Money::from("1000000 USD"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::USD()),
    );
    CashAccount::new(state, true, false)
}

#[rstest]
fn test_reconcile_fill_report_bootstraps_external_order(mut execution_engine: ExecutionEngine) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-MISSING");
    let venue_order_id = VenueOrderId::from("V-001");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let report = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-001"),
        Quantity::from(50_000),
        Price::from("1.00000"),
    );

    execution_engine.reconcile_fill_report(&report);

    // The engine creates an external order from the lone fill so venue-initiated
    // closures (e.g. Hyperliquid liquidations) that arrive without a companion
    // order status report still update the local order/position state.
    let cache = execution_engine.cache().borrow();
    let order = cache
        .order(&client_order_id)
        .expect("external order should be created from fill report");
    assert_eq!(order.order_type(), OrderType::Market);
    assert_eq!(order.quantity(), Quantity::from(50_000));
    assert_eq!(order.filled_qty(), Quantity::from(50_000));
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.trade_ids().len(), 1);
    assert_eq!(*order.trade_ids()[0], TradeId::from("T-001"));
    // Lock the policy for venue-initiated closes: IOC, reduce-only, EXTERNAL strategy.
    assert_eq!(order.time_in_force(), TimeInForce::Ioc);
    assert!(order.is_reduce_only());
    assert_eq!(order.strategy_id(), StrategyId::from("EXTERNAL"));
}

#[rstest]
#[case::venue_order_id(None)]
#[case::client_order_id(Some(ClientOrderId::from("O-MULTI-FILL")))]
fn test_reconcile_fill_report_bootstraps_multiple_fills_once(
    #[case] client_order_id: Option<ClientOrderId>,
    #[values(false, true)] allow_overfills: bool,
) {
    let mut execution_engine = ExecutionEngine::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::new(RefCell::new(Cache::default())),
        Some(ExecutionEngineConfig {
            allow_overfills,
            ..Default::default()
        }),
    );

    let instrument = audusd_sim();
    let venue_order_id = VenueOrderId::from("V-MULTI-FILL");
    let resolved_id = client_order_id.unwrap_or_else(|| ClientOrderId::from("V-MULTI-FILL"));
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let first = create_fill_report(
        instrument.id(),
        client_order_id,
        venue_order_id,
        TradeId::from("T-FIRST"),
        Quantity::from(50_000),
        Price::from("1.00000"),
    );
    let mut second = create_fill_report(
        instrument.id(),
        client_order_id,
        venue_order_id,
        TradeId::from("T-SECOND"),
        Quantity::from(25_000),
        Price::from("1.10000"),
    );
    second.commission = Money::from("0.23 USD");

    execution_engine.reconcile_fill_report(&first);
    assert_eq!(
        execution_engine
            .cache()
            .borrow()
            .order(&resolved_id)
            .unwrap()
            .status(),
        OrderStatus::Filled,
    );
    execution_engine.reconcile_fill_report(&second);

    let event_count = execution_engine
        .cache()
        .borrow()
        .order(&resolved_id)
        .unwrap()
        .events()
        .len();

    for replay in [&first, &second] {
        execution_engine.reconcile_fill_report(replay);
        let cache = execution_engine.cache().borrow();
        let order = cache.order(&resolved_id).unwrap();
        assert_eq!(order.quantity(), Quantity::from(75_000));
        assert_eq!(order.filled_qty(), Quantity::from(75_000));
        assert_eq!(order.leaves_qty(), Quantity::from(0));
        assert_eq!(order.overfill_qty(), Quantity::from(0));
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.events().len(), event_count);
        assert_eq!(order.trade_ids(), vec![&first.trade_id, &second.trade_id]);
        assert_eq!(
            order.commissions().get(&Currency::USD()),
            Some(&Money::from("0.33 USD")),
        );
    }
}

#[rstest]
#[case::external(false, None)]
#[case::claimed(true, None)]
#[case::canceled(false, Some(OrderStatus::Canceled))]
#[case::expired(false, Some(OrderStatus::Expired))]
fn test_reconcile_fill_report_liquidation_in_parts(
    mut execution_engine: ExecutionEngine,
    #[case] claimed: bool,
    #[case] status_before_second: Option<OrderStatus>,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let account_id = AccountId::test_default();
    let client_id = ClientId::from("STUB");

    let client = StubExecutionClient::new(
        client_id,
        account_id,
        instrument.id().venue,
        OmsType::Netting,
        None,
    );

    execution_engine.register_client(Box::new(client)).unwrap();
    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.add_instrument(instrument.clone()).unwrap();
        cache.add_account(CashAccount::default().into()).unwrap();
    }

    if claimed {
        execution_engine
            .register_external_order_claims(
                StrategyId::from("CLAIMED-001"),
                &HashSet::from([instrument.id()]),
            )
            .unwrap();
    }

    let opening = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-OPEN"))
        .strategy_id(StrategyId::external())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(opening.clone(), None, Some(client_id), true)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(&opening, account_id));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &opening,
        account_id,
        VenueOrderId::from("V-OPEN"),
    ));
    let opening_fill = TestOrderEventStubs::filled(
        &opening,
        &instrument,
        Some(TradeId::from("T-OPEN")),
        None,
        Some(Price::from("1.00000")),
        Some(Quantity::from(100_000)),
        Some(LiquiditySide::Taker),
        Some(Money::from("0.17 USD")),
        Some(UnixNanos::from(1)),
        Some(account_id),
    );
    execution_engine.process(&opening_fill);

    let venue_order_id = VenueOrderId::from("V-LIQUIDATION");
    let client_order_id = ClientOrderId::from("V-LIQUIDATION");
    let mut first = create_fill_report(
        instrument.id(),
        None,
        venue_order_id,
        TradeId::from("T-LIQUIDATION-1"),
        Quantity::from(40_000),
        Price::from("1.10000"),
    );
    first.order_side = OrderSide::Sell;
    first.commission = Money::from("0.11 USD");
    let mut second = create_fill_report(
        instrument.id(),
        None,
        venue_order_id,
        TradeId::from("T-LIQUIDATION-2"),
        Quantity::from(60_000),
        Price::from("1.20000"),
    );
    second.order_side = OrderSide::Sell;
    second.commission = Money::from("0.23 USD");
    second.ts_event = UnixNanos::from(2_000_000);

    execution_engine.reconcile_fill_report(&first);
    {
        let cache = execution_engine.cache().borrow();
        assert_eq!(
            cache.order(&client_order_id).unwrap().status(),
            OrderStatus::Filled
        );
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from(60_000));
    }

    if let Some(status) = status_before_second {
        let mut report = create_order_status_report(
            Some(client_order_id),
            venue_order_id,
            instrument.id(),
            status,
            Quantity::from(100_000),
            Quantity::from(100_000),
        )
        .with_avg_px(dec!(1.16));
        report.order_side = OrderSide::Sell.into();
        report.order_type = OrderType::Market;
        report.time_in_force = TimeInForce::Ioc;
        report.price = None;

        execution_engine.reconcile_order_status_report(&report);

        let cache = execution_engine.cache().borrow();
        let order = cache.order(&client_order_id).unwrap();
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(order.filled_qty(), first.last_qty);
        assert_eq!(order.trade_ids(), vec![&first.trade_id]);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from(60_000));
        assert_eq!(positions[0].commissions(), vec![Money::from("0.28 USD")]);
    }

    execution_engine.reconcile_fill_report(&second);

    let (order_before, position_before) = {
        let cache = execution_engine.cache().borrow();
        let order = cache.order(&client_order_id).unwrap();
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        let position = &positions[0];
        assert_eq!(order.quantity(), Quantity::from(100_000));
        assert_eq!(order.filled_qty(), Quantity::from(100_000));
        assert_eq!(order.avg_px(), Some(dec!(1.16)));
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(position.side, PositionSide::Flat);
        assert_eq!(position.quantity, Quantity::from(0));
        assert_eq!(position.realized_pnl, Some(Money::from("15999.49 USD")));
        assert_eq!(position.commissions(), vec![Money::from("0.51 USD")]);
        let fills: Vec<_> = position
            .events
            .iter()
            .map(|fill| (fill.trade_id, fill.last_qty, fill.last_px, fill.commission))
            .collect();
        assert_eq!(
            fills,
            vec![
                (
                    TradeId::from("T-OPEN"),
                    Quantity::from(100_000),
                    Price::from("1.00000"),
                    Some(Money::from("0.17 USD"))
                ),
                (
                    first.trade_id,
                    first.last_qty,
                    first.last_px,
                    Some(first.commission)
                ),
                (
                    second.trade_id,
                    second.last_qty,
                    second.last_px,
                    Some(second.commission)
                ),
            ]
        );
        let replayed =
            OrderAny::from_events(order.events().into_iter().cloned().collect()).unwrap();
        assert_eq!(
            serde_json::to_value(&replayed).unwrap(),
            serde_json::to_value(&*order).unwrap()
        );

        (
            serde_json::to_value(&*order).unwrap(),
            serde_json::to_value(&**position).unwrap(),
        )
    };

    for replay in [&first, &second] {
        execution_engine.reconcile_fill_report(replay);
        let cache = execution_engine.cache().borrow();
        assert_eq!(
            serde_json::to_value(&*cache.order(&client_order_id).unwrap()).unwrap(),
            order_before
        );
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(
            serde_json::to_value(&*positions[0]).unwrap(),
            position_before
        );
    }
}

#[rstest]
#[case::partially_filled(OrderStatus::PartiallyFilled)]
#[case::filled(OrderStatus::Filled)]
fn test_reconcile_fill_report_waits_for_trades_after_quantity_update(
    mut execution_engine: ExecutionEngine,
    #[case] status: OrderStatus,
) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-FILL-QUANTITY");
    let venue_order_id = VenueOrderId::from("V-FILL-QUANTITY");
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let first = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-FIRST"),
        Quantity::from(40_000),
        Price::from("1.00000"),
    );
    execution_engine.reconcile_fill_report(&first);
    let mut report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        first.last_qty,
    )
    .with_avg_px(dec!(1.00));
    report.order_type = OrderType::Market;
    report.time_in_force = TimeInForce::Ioc;
    report.price = None;
    execution_engine.reconcile_order_status_report(&report);

    let second = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-SECOND"),
        Quantity::from(20_000),
        Price::from("1.10000"),
    );
    execution_engine.reconcile_fill_report(&second);

    let before = {
        let cache = execution_engine.cache().borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.status(), OrderStatus::PartiallyFilled);
        assert_eq!(order.filled_qty(), Quantity::from(60_000));
        serde_json::to_value(&*order).unwrap()
    };

    report.order_status = status;
    report.filled_qty = Quantity::from(if status == OrderStatus::Filled {
        100_000
    } else {
        80_000
    });

    report.avg_px = Some(dec!(1.05));
    execution_engine.reconcile_order_status_report(&report);
    assert_eq!(
        serde_json::to_value(
            &*execution_engine
                .cache()
                .borrow()
                .order(&client_order_id)
                .unwrap()
        )
        .unwrap(),
        before
    );

    let third = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-THIRD"),
        Quantity::from(40_000),
        Price::from("1.20000"),
    );
    execution_engine.reconcile_fill_report(&third);
    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.quantity(), Quantity::from(100_000));
    assert_eq!(order.filled_qty(), Quantity::from(100_000));
    assert_eq!(order.avg_px(), Some(dec!(1.10)));
    assert_eq!(
        order.trade_ids(),
        vec![&first.trade_id, &second.trade_id, &third.trade_id]
    );
    assert_eq!(
        order.commissions().get(&Currency::USD()),
        Some(&Money::from("0.30 USD"))
    );
}

#[rstest]
#[case::partially_filled(50_000)]
#[case::filled(100_000)]
fn test_reconcile_fill_report_preserves_owned_order_overfill_guard(
    mut execution_engine: ExecutionEngine,
    #[case] first_qty: i64,
    #[values(false, true)] forged_tag: bool,
) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-OWNED");
    let venue_order_id = VenueOrderId::from("V-OWNED");

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .tags(if forged_tag {
            vec![Ustr::from(FILL_REPORT_ORDER_TAG)]
        } else {
            vec![]
        })
        .build();

    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.add_instrument(instrument.clone().into()).unwrap();
        cache.add_order(order.clone(), None, None, true).unwrap();
    }

    execution_engine.process(&TestOrderEventStubs::submitted(
        &order,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        venue_order_id,
    ));
    let first = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-OWNED-1"),
        Quantity::from(first_qty),
        Price::from("1.00000"),
    );
    let second = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-OWNED-2"),
        Quantity::from(100_000),
        Price::from("1.10000"),
    );
    execution_engine.reconcile_fill_report(&first);
    let before = serde_json::to_value(
        &*execution_engine
            .cache()
            .borrow()
            .order(&client_order_id)
            .unwrap(),
    )
    .unwrap();

    execution_engine.reconcile_fill_report(&second);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert!(!order.is_fill_report_order());
    assert_eq!(order.quantity(), Quantity::from(100_000));
    assert_eq!(order.filled_qty(), Quantity::from(first_qty));
    assert_eq!(serde_json::to_value(&*order).unwrap(), before);
}

#[rstest]
#[case::instrument("instrument")]
#[case::side("side")]
#[case::account("account")]
#[case::venue_order("venue")]
#[case::client_order("client")]
fn test_reconcile_fill_report_rejects_mismatched_synthetic_identity(
    mut execution_engine: ExecutionEngine,
    #[case] field: &str,
) {
    let instrument = audusd_sim();
    let other_instrument = gbpusd_sim();
    let client_order_id = ClientOrderId::from("O-IDENTITY");
    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache.add_instrument(instrument.clone().into()).unwrap();
        cache
            .add_instrument(other_instrument.clone().into())
            .unwrap();
    }

    let first = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        VenueOrderId::from("V-IDENTITY"),
        TradeId::from("T-IDENTITY-1"),
        Quantity::from(1),
        Price::from("1.00000"),
    );
    execution_engine.reconcile_fill_report(&first);
    let before = serde_json::to_value(
        &*execution_engine
            .cache()
            .borrow()
            .order(&client_order_id)
            .unwrap(),
    )
    .unwrap();
    let mut invalid = first;
    invalid.report_id = UUID4::new();
    invalid.trade_id = TradeId::from("T-IDENTITY-2");
    match field {
        "instrument" => invalid.instrument_id = other_instrument.id(),
        "side" => invalid.order_side = OrderSide::Sell,
        "account" => invalid.account_id = AccountId::from("OTHER-001"),
        "venue" => invalid.venue_order_id = VenueOrderId::from("V-OTHER"),
        "client" => invalid.client_order_id = Some(ClientOrderId::from("O-OTHER")),
        _ => unreachable!(),
    }

    execution_engine.reconcile_fill_report(&invalid);

    assert_eq!(
        serde_json::to_value(
            &*execution_engine
                .cache()
                .borrow()
                .order(&client_order_id)
                .unwrap()
        )
        .unwrap(),
        before
    );
}

#[rstest]
fn test_reconcile_fill_report_bootstrap_uses_claimed_strategy(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-CLAIMED");
    let venue_order_id = VenueOrderId::from("V-CLAIMED-001");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let strategy_id = StrategyId::from("MyStrategy-001");
    let mut instruments = HashSet::new();
    instruments.insert(instrument.id());
    execution_engine
        .register_external_order_claims(strategy_id, &instruments)
        .unwrap();

    let report = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-CLAIMED-001"),
        Quantity::from(50_000),
        Price::from("1.00000"),
    );

    execution_engine.reconcile_fill_report(&report);

    let cache = execution_engine.cache().borrow();
    let order = cache
        .order(&client_order_id)
        .expect("external order should be created from fill report");
    assert_eq!(order.strategy_id(), strategy_id);
}

#[rstest]
fn test_reconcile_fill_report_skips_when_instrument_missing(mut execution_engine: ExecutionEngine) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-MISSING");

    let report = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        VenueOrderId::from("V-001"),
        TradeId::from("T-001"),
        Quantity::from(50_000),
        Price::from("1.00000"),
    );

    execution_engine.reconcile_fill_report(&report);

    // Without an instrument the engine cannot bootstrap an external order.
    let cache = execution_engine.cache().borrow();
    assert!(!cache.order_exists(&client_order_id));
}

fn report_hold_engine(hold: bool) -> (Rc<RefCell<ExecutionEngine>>, Rc<RefCell<VirtualClock>>) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let engine = Rc::new(RefCell::new(ExecutionEngine::new(
        clock.clone(),
        cache,
        None,
    )));

    if hold {
        ExecutionEngine::hold_reports_without_instrument(&engine);
    }
    (engine, clock)
}

// Caches and publishes the instrument as the data engine does
fn publish_cached_instrument(engine: &Rc<RefCell<ExecutionEngine>>, instrument: &InstrumentAny) {
    let cache = engine.borrow().cache().clone();
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    msgbus::publish_instrument(
        switchboard::get_instrument_topic(instrument.id()),
        instrument,
    );
}

fn fire_timers(clock: &Rc<RefCell<VirtualClock>>, to: UnixNanos) {
    let events = clock.borrow_mut().advance_time(to, true);
    let handlers = clock.borrow().match_handlers(events);
    for handler in handlers {
        handler.callback.call(handler.event);
    }
}

fn held_fill_report(client_order_id: &str, trade_id: &str, qty: u64) -> ExecutionReport {
    ExecutionReport::Fill(Box::new(create_fill_report(
        audusd_sim().id(),
        Some(ClientOrderId::from(client_order_id)),
        VenueOrderId::from(format!("V-{client_order_id}").as_str()),
        TradeId::from(trade_id),
        Quantity::from(qty),
        Price::from("1.00000"),
    )))
}

fn order_trade_ids(
    engine: &Rc<RefCell<ExecutionEngine>>,
    client_order_id: &str,
) -> Option<Vec<TradeId>> {
    let engine = engine.borrow();
    let cache = engine.cache().borrow();
    cache
        .order(&ClientOrderId::from(client_order_id))
        .map(|order| order.trade_ids().into_iter().copied().collect())
}

// A live fill report that arrives before its instrument is reconciled once the instrument is
// published, and only once; without the hold, as in a backtest, it is dropped as before
#[rstest]
#[case::held(true, Some(vec![TradeId::from("T-001")]))]
#[case::not_held(false, None)]
fn test_fill_report_before_instrument_reconciles_when_instrument_arrives(
    #[case] hold: bool,
    #[case] expected: Option<Vec<TradeId>>,
) {
    let (engine, clock) = report_hold_engine(hold);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());

    engine
        .borrow_mut()
        .reconcile_execution_report(&held_fill_report("O-HELD", "T-001", 50_000));
    let before = order_trade_ids(&engine, "O-HELD");
    publish_cached_instrument(&engine, &instrument);
    publish_cached_instrument(&engine, &instrument);
    fire_timers(&clock, UnixNanos::from(2 * REPORT_HOLD_TIMEOUT.as_u64()));

    assert_eq!(before, None);
    assert_eq!(order_trade_ids(&engine, "O-HELD"), expected);
}

// A report whose instrument is not published within the bound is dropped at the bound
#[rstest]
#[case::before_bound(REPORT_HOLD_TIMEOUT.as_u64() - 1, Some(vec![TradeId::from("T-001")]))]
#[case::at_bound(REPORT_HOLD_TIMEOUT.as_u64(), None)]
fn test_held_report_drops_at_bound(
    #[case] elapsed_ns: u64,
    #[case] expected: Option<Vec<TradeId>>,
) {
    let (engine, clock) = report_hold_engine(true);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());

    engine
        .borrow_mut()
        .reconcile_execution_report(&held_fill_report("O-HELD", "T-001", 50_000));
    fire_timers(&clock, UnixNanos::from(elapsed_ns));
    publish_cached_instrument(&engine, &instrument);

    assert_eq!(order_trade_ids(&engine, "O-HELD"), expected);
}

// Reports held for one instrument are reconciled in the order they arrived
#[rstest]
fn test_held_reports_reconcile_in_arrival_order() {
    let (engine, _clock) = report_hold_engine(true);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());

    for (trade_id, qty) in [("T-001", 30_000), ("T-002", 20_000)] {
        engine
            .borrow_mut()
            .reconcile_execution_report(&held_fill_report("O-HELD", trade_id, qty));
    }
    publish_cached_instrument(&engine, &instrument);

    assert_eq!(
        order_trade_ids(&engine, "O-HELD"),
        Some(vec![TradeId::from("T-001"), TradeId::from("T-002")])
    );
}

// An order status report of an order the cache does not hold waits for its instrument too
#[rstest]
fn test_order_status_report_before_instrument_creates_order_when_instrument_arrives() {
    let (engine, _clock) = report_hold_engine(true);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let report = create_order_status_report(
        Some(ClientOrderId::from("O-HELD")),
        VenueOrderId::from("V-HELD"),
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(100_000),
        Quantity::from(0),
    );

    engine
        .borrow_mut()
        .reconcile_execution_report(&ExecutionReport::Order(Box::new(report)));
    let before = engine
        .borrow()
        .cache()
        .borrow()
        .order_exists(&ClientOrderId::from("O-HELD"));
    publish_cached_instrument(&engine, &instrument);

    let engine = engine.borrow();
    let cache = engine.cache().borrow();
    let order = cache.order(&ClientOrderId::from("O-HELD")).unwrap();
    assert!(!before);
    assert_eq!(
        (order.status(), order.quantity()),
        (OrderStatus::Accepted, Quantity::from(100_000))
    );
}

// Beyond the cap the oldest held report is dropped
#[rstest]
fn test_held_reports_drop_oldest_beyond_cap() {
    let (engine, _clock) = report_hold_engine(true);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());

    for index in 0..=REPORT_HOLD_CAPACITY {
        engine
            .borrow_mut()
            .reconcile_execution_report(&held_fill_report(
                &format!("O-HELD-{index}"),
                &format!("T-{index}"),
                1_000,
            ));
    }
    publish_cached_instrument(&engine, &instrument);

    let last = REPORT_HOLD_CAPACITY;
    assert_eq!(order_trade_ids(&engine, "O-HELD-0"), None);
    assert_eq!(
        order_trade_ids(&engine, "O-HELD-1"),
        Some(vec![TradeId::from("T-1")])
    );
    assert_eq!(
        order_trade_ids(&engine, &format!("O-HELD-{last}")),
        Some(vec![TradeId::from(format!("T-{last}").as_str())])
    );
}

// An instrument cached without being published, as from a request response, does not release
// held reports; the bound applies them instead of dropping them
#[rstest]
fn test_held_report_applies_at_bound_when_instrument_cached_unpublished() {
    let (engine, clock) = report_hold_engine(true);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());

    engine
        .borrow_mut()
        .reconcile_execution_report(&held_fill_report("O-HELD", "T-001", 50_000));
    let cache = engine.borrow().cache().clone();
    cache.borrow_mut().add_instrument(instrument).unwrap();
    let before = order_trade_ids(&engine, "O-HELD");
    fire_timers(&clock, UnixNanos::from(REPORT_HOLD_TIMEOUT.as_u64()));

    assert_eq!(before, None);
    assert_eq!(
        order_trade_ids(&engine, "O-HELD"),
        Some(vec![TradeId::from("T-001")])
    );
}

// Stopping or resetting the engine drops held reports, unsubscribes from their instruments,
// and cancels the bound's alert; a report held afterwards arms a new one
#[rstest]
#[case::stop(false)]
#[case::reset(true)]
fn test_held_reports_cleared_on_stop_and_reset(#[case] reset: bool) {
    let (engine, clock) = report_hold_engine(true);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());

    engine
        .borrow_mut()
        .reconcile_execution_report(&held_fill_report("O-HELD", "T-001", 50_000));
    let armed = clock.borrow().timer_names().len();

    if reset {
        engine.borrow_mut().reset();
    } else {
        engine.borrow_mut().stop();
    }
    let after_clear = clock.borrow().timer_names().len();
    publish_cached_instrument(&engine, &instrument);
    let released = order_trade_ids(&engine, "O-HELD");
    engine
        .borrow_mut()
        .reconcile_execution_report(&ExecutionReport::Fill(Box::new(create_fill_report(
            InstrumentId::from("EUR/USD.SIM"),
            Some(ClientOrderId::from("O-LATER")),
            VenueOrderId::from("V-LATER"),
            TradeId::from("T-002"),
            Quantity::from(50_000),
            Price::from("1.00000"),
        ))));
    let rearmed = clock.borrow().timer_names().len();

    assert_eq!((armed, after_clear, rearmed), (1, 0, 1));
    assert_eq!(released, None);
}

// An order status report of a cached order needs no instrument, so reports held for its
// instrument do not hold it back
#[rstest]
fn test_order_status_report_of_cached_order_applies_while_instrument_reports_held() {
    let (engine, _clock) = report_hold_engine(true);
    let instrument_id = audusd_sim().id();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-CACHED"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    let cache = engine.borrow().cache().clone();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    engine.borrow_mut().process(&TestOrderEventStubs::submitted(
        &order,
        AccountId::test_default(),
    ));
    engine.borrow_mut().process(&TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from("V-CACHED"),
    ));

    engine
        .borrow_mut()
        .reconcile_execution_report(&held_fill_report("O-HELD", "T-001", 50_000));
    let report = create_order_status_report(
        Some(ClientOrderId::from("O-CACHED")),
        VenueOrderId::from("V-CACHED"),
        instrument_id,
        OrderStatus::Canceled,
        Quantity::from(100_000),
        Quantity::from(0),
    );
    engine
        .borrow_mut()
        .reconcile_execution_report(&ExecutionReport::Order(Box::new(report)));

    let status = cache
        .borrow()
        .order(&ClientOrderId::from("O-CACHED"))
        .map(|order| order.status());
    assert_eq!(status, Some(OrderStatus::Canceled));
}

#[rstest]
fn test_reconcile_fill_report_applies_fill_event(mut execution_engine: ExecutionEngine) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&submitted);

    let accepted = TestOrderEventStubs::accepted(&order, AccountId::test_default(), venue_order_id);
    execution_engine.process(&accepted);

    let report = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-001"),
        Quantity::from(50_000),
        Price::from("1.00000"),
    );

    execution_engine.reconcile_fill_report(&report);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.filled_qty(), Quantity::from(50_000));
    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
}

#[rstest]
#[case(OrderStatus::Canceled)]
#[case(OrderStatus::Expired)]
fn test_reconcile_fill_report_recovers_terminal_fill_once(
    mut execution_engine: ExecutionEngine,
    #[case] terminal_status: OrderStatus,
) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-LATE-001");
    let venue_order_id = VenueOrderId::from("V-LATE-001");
    let trade_id = TradeId::from("T-LATE-001");

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(
        &order,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        venue_order_id,
    ));

    let terminal_event = match terminal_status {
        OrderStatus::Canceled => {
            TestOrderEventStubs::canceled(&order, AccountId::test_default(), Some(venue_order_id))
        }
        OrderStatus::Expired => OrderEventAny::Expired(build_order_expired(
            order.trader_id(),
            order.strategy_id(),
            instrument.id(),
            client_order_id,
            venue_order_id,
            AccountId::test_default(),
        )),
        _ => unreachable!(),
    };

    execution_engine.process(&terminal_event);
    let report = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        trade_id,
        Quantity::from(50_000),
        Price::from("1.00000"),
    );

    execution_engine.reconcile_fill_report(&report);

    let order_event_count = {
        let cache = execution_engine.cache().borrow();
        let recovered_order = cache.order(&client_order_id).unwrap();
        assert_eq!(recovered_order.status(), terminal_status);
        assert_eq!(recovered_order.client_order_id(), client_order_id);
        assert_eq!(recovered_order.filled_qty(), Quantity::from(50_000));
        assert_eq!(recovered_order.leaves_qty(), Quantity::from(50_000));
        assert_eq!(
            recovered_order.commissions().get(&Currency::USD()).copied(),
            Some(Money::from("0.1 USD"))
        );
        assert!(cache.is_order_closed(&client_order_id));
        assert!(!cache.is_order_open(&client_order_id));
        let positions = cache.positions(None, None, None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from(50_000));
        assert_eq!(positions[0].commissions(), vec![Money::from("0.1 USD")]);
        assert_eq!(positions[0].trade_ids, AHashSet::from_iter([trade_id]));
        recovered_order.events().len()
    };

    execution_engine.reconcile_fill_report(&report);

    let cache = execution_engine.cache().borrow();
    let replayed_order = cache.order(&client_order_id).unwrap();
    assert_eq!(replayed_order.events().len(), order_event_count);
    assert_eq!(replayed_order.status(), terminal_status);
    assert_eq!(replayed_order.filled_qty(), Quantity::from(50_000));
    let positions = cache.positions(None, None, None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from(50_000));
    assert_eq!(positions[0].commissions(), vec![Money::from("0.1 USD")]);
    assert_eq!(positions[0].trade_ids, AHashSet::from_iter([trade_id]));
}

#[rstest]
fn test_reconcile_fill_report_finds_order_by_venue_order_id(mut execution_engine: ExecutionEngine) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&submitted);

    let accepted = TestOrderEventStubs::accepted(&order, AccountId::test_default(), venue_order_id);
    execution_engine.process(&accepted);

    // Report without client_order_id - should find by venue_order_id
    let report = create_fill_report(
        instrument.id(),
        None,
        venue_order_id,
        TradeId::from("T-001"),
        Quantity::from(100_000),
        Price::from("1.00000"),
    );

    execution_engine.reconcile_fill_report(&report);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.filled_qty(), Quantity::from(100_000));
    assert_eq!(order.status(), OrderStatus::Filled);
}

#[rstest]
#[case::cached(false)]
#[case::purged(true)]
fn test_reconcile_fill_report_uses_report_account_for_position(
    mut execution_engine: ExecutionEngine,
    #[case] purged: bool,
) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-ACCOUNT-001");
    let venue_order_id = VenueOrderId::from("V-ACCOUNT-001");
    let report_account_id = AccountId::from("A-001");
    let order_account_id = AccountId::from("B-001");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(cash_account_for(report_account_id).into())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(cash_account_for(order_account_id).into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine.process(&TestOrderEventStubs::submitted(&order, order_account_id));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        order_account_id,
        venue_order_id,
    ));

    if purged {
        let canceled =
            TestOrderEventStubs::canceled(&order, order_account_id, Some(venue_order_id));
        execution_engine.process(&canceled);
        execution_engine
            .cache()
            .borrow_mut()
            .purge_order(client_order_id, false)
            .unwrap();
    }

    let report = create_fill_report_with_account(
        report_account_id,
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-ACCOUNT-001"),
        Quantity::from(50_000),
        Price::from("1.00000"),
    );

    execution_engine.reconcile_fill_report(&report);

    let cache = execution_engine.cache().borrow();
    let report_account_positions = cache.positions(
        None,
        Some(&instrument.id()),
        None,
        Some(&report_account_id),
        None,
    );
    let order_account_positions = cache.positions(
        None,
        Some(&instrument.id()),
        None,
        Some(&order_account_id),
        None,
    );

    assert_eq!(report_account_positions.len(), 1);
    assert_eq!(report_account_positions[0].account_id, report_account_id);
    assert_eq!(report_account_positions[0].instrument_id, instrument.id());
    assert!(order_account_positions.is_empty());
}

#[rstest]
fn test_handle_fill_skips_duplicate_trade_id_already_on_position(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    let instrument_any = InstrumentAny::CurrencyPair(instrument.clone());
    let account_id = AccountId::test_default();
    let trade_id = TradeId::from("T-POS-DUP");
    let order_1_id = ClientOrderId::from("O-POS-DUP-1");
    let order_2_id = ClientOrderId::from("O-POS-DUP-2");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument_any.clone())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();

    let order_1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(order_1_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let order_2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(order_2_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order_1.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order_2.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    execution_engine.process(&TestOrderEventStubs::submitted(&order_1, account_id));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order_1,
        account_id,
        VenueOrderId::from("V-POS-DUP-1"),
    ));
    execution_engine.process(&TestOrderEventStubs::submitted(&order_2, account_id));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order_2,
        account_id,
        VenueOrderId::from("V-POS-DUP-2"),
    ));

    let order_1 = execution_engine
        .cache()
        .borrow()
        .order(&order_1_id)
        .unwrap()
        .clone();
    let fill_1 = TestOrderEventStubs::filled(
        &order_1,
        &instrument_any,
        Some(trade_id),
        None,
        Some(Price::from("1.00000")),
        Some(Quantity::from(50_000)),
        Some(LiquiditySide::Taker),
        Some(Money::from("0 USD")),
        None,
        Some(account_id),
    );
    execution_engine.process(&fill_1);

    let order_2 = execution_engine
        .cache()
        .borrow()
        .order(&order_2_id)
        .unwrap()
        .clone();
    let fill_2 = TestOrderEventStubs::filled(
        &order_2,
        &instrument_any,
        Some(trade_id),
        None,
        Some(Price::from("1.00000")),
        Some(Quantity::from(50_000)),
        Some(LiquiditySide::Taker),
        Some(Money::from("0 USD")),
        None,
        Some(account_id),
    );
    execution_engine.process(&fill_2);

    let cache = execution_engine.cache().borrow();
    let order_2 = cache.order(&order_2_id).unwrap();
    let positions = cache.positions(None, Some(&instrument.id()), None, Some(&account_id), None);

    assert_eq!(order_2.status(), OrderStatus::Accepted);
    assert_eq!(order_2.filled_qty(), Quantity::from(0));
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from(50_000));
    assert!(positions[0].trade_ids.contains(&trade_id));
}

fn create_position_report(
    instrument_id: InstrumentId,
    position_side: PositionSide,
    quantity: Quantity,
    venue_position_id: Option<PositionId>,
) -> PositionStatusReport {
    PositionStatusReport::new(
        AccountId::test_default(),
        instrument_id,
        position_side,
        quantity,
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None, // report_id
        venue_position_id,
        None, // avg_px_open
    )
}

#[rstest]
fn test_reconcile_position_report_netting_mode(mut execution_engine: ExecutionEngine) {
    let instrument = audusd_sim();
    let position = stub_position_long(instrument.clone());
    let position_before = serde_json::to_value(&position).unwrap();

    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache
            .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
            .unwrap();
        cache.add_position(&position, OmsType::Netting).unwrap();
    }

    // No venue_position_id = netting mode
    let report = create_position_report(
        instrument.id(),
        PositionSide::Long,
        Quantity::from(100_000),
        None,
    );
    capture_reconciliation_logs();

    execution_engine.reconcile_position_report(&report);

    let cached_position = execution_engine
        .cache()
        .borrow()
        .position_owned(&position.id)
        .unwrap();
    assert_eq!(
        take_reconciliation_logs(),
        vec![(
            Level::Warn,
            format!(
                "Position discrepancy for {}: cached=1, venue=100000",
                instrument.id(),
            ),
        )],
    );
    assert_eq!(
        serde_json::to_value(&cached_position).unwrap(),
        position_before,
    );
}

fn open_external_audusd_position(
    execution_engine: &mut ExecutionEngine,
    tags: Option<Vec<Ustr>>,
) -> ClientOrderId {
    let instrument = audusd_sim();
    let account_id = AccountId::test_default();
    let client_order_id = ClientOrderId::from("O-OPENING-1");
    let venue_order_id = VenueOrderId::from("PERM-1");
    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache
            .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
            .unwrap();
        cache
            .add_account(cash_account_for(account_id).into())
            .unwrap();
    }

    execution_engine.register_oms_type(StrategyId::external(), OmsType::Netting);

    let mut builder = OrderTestBuilder::new(OrderType::Market);
    builder
        .trader_id(TraderId::test_default())
        .strategy_id(StrategyId::external())
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000));

    if let Some(tags) = tags {
        builder.tags(tags);
    }

    let order = builder.build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    execution_engine.process(&submitted);
    let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
    execution_engine.process(&accepted);

    let mut fill = build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        client_order_id,
        venue_order_id,
        account_id,
        TradeId::from("T-OPENING"),
        OrderSide::Buy,
        OrderType::Market,
        Quantity::from(100_000),
        Price::from("1.00000"),
        instrument.quote_currency(),
        LiquiditySide::Taker,
        None,
        None,
    );
    fill.ts_event = UnixNanos::from(9_000_000);
    execution_engine.process(&OrderEventAny::Filled(fill));

    client_order_id
}

#[rstest]
#[case::reconciliation_opened_earlier_fill(true, 1_000_000, dec!(100_000), false)]
#[case::fill_opened_earlier_fill(false, 1_000_000, dec!(200_000), true)]
#[case::reconciliation_opened_same_ts_fill(true, 9_000_000, dec!(200_000), true)]
#[case::reconciliation_opened_later_fill(true, 10_000_000, dec!(200_000), true)]
fn test_reconcile_fill_report_does_not_reopen_snapshot_reconciled_position(
    mut execution_engine: ExecutionEngine,
    #[case] reconciliation_opened: bool,
    #[case] replay_ts_event: u64,
    #[case] expected_qty: Decimal,
    #[case] expected_replay_on_position: bool,
) {
    let instrument = audusd_sim();
    let replay_venue_order_id = VenueOrderId::from("PERM-2");
    let replay_trade_id = TradeId::from("T-REPLAY");
    let tags = reconciliation_opened.then(|| vec![Ustr::from(RECONCILIATION_ORDER_TAG)]);
    let opening_client_order_id = open_external_audusd_position(&mut execution_engine, tags);

    let mut replayed = create_fill_report(
        instrument.id(),
        None,
        replay_venue_order_id,
        replay_trade_id,
        Quantity::from(100_000),
        Price::from("1.00000"),
    );
    replayed.ts_event = UnixNanos::from(replay_ts_event);
    execution_engine.reconcile_fill_report(&replayed);

    let cache = execution_engine.cache().borrow();
    let replay_client_order_id = cache
        .client_order_id(&replay_venue_order_id)
        .copied()
        .unwrap();
    let replay_order = cache.order(&replay_client_order_id).unwrap();
    let positions = cache.positions_open(None, Some(&instrument.id()), None, None, None);

    assert_eq!(replay_order.status(), OrderStatus::Filled);
    assert_eq!(replay_order.filled_qty(), Quantity::from(100_000));
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].opening_order_id, opening_client_order_id);
    assert_eq!(positions[0].signed_decimal_qty(), expected_qty);
    assert_eq!(
        positions[0].trade_ids.contains(&replay_trade_id),
        expected_replay_on_position
    );
}

#[rstest]
fn test_reconcile_fill_report_preserves_snapshot_for_unlinked_hedging_order(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    let opening = open_external_audusd_position(
        &mut execution_engine,
        Some(vec![Ustr::from(RECONCILIATION_ORDER_TAG)]),
    );
    execution_engine.register_oms_type(StrategyId::external(), OmsType::Hedging);
    let client_order_id = ClientOrderId::from("O-HEDGE-REPLAY");
    let venue_order_id = VenueOrderId::from("V-HEDGE-REPLAY");
    let report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(25_000),
        Quantity::from(0),
    );
    execution_engine.reconcile_order_status_report(&report);
    let trade_id = TradeId::from("T-HEDGE-REPLAY");
    let mut fill = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        trade_id,
        Quantity::from(25_000),
        Price::from("1.00000"),
    );
    fill.commission = Money::from("1.23 USD");
    execution_engine.reconcile_fill_report(&fill);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    let positions = cache.positions_open(None, Some(&instrument.id()), None, None, None);

    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), Quantity::from(25_000));
    assert_eq!(order.trade_ids().len(), 1);
    assert_eq!(**order.trade_ids().first().unwrap(), trade_id);
    assert_eq!(
        order.commissions().get(&Currency::USD()).copied(),
        Some(Money::from("1.23 USD"))
    );
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].opening_order_id, opening);
    assert_eq!(positions[0].signed_decimal_qty(), dec!(100_000));
    assert!(!positions[0].trade_ids.contains(&trade_id));
}

#[rstest]
#[case::snapshot_covers_fill(true, 1_000_000, dec!(100_000), false)]
#[case::ordinary_position(false, 1_000_000, dec!(200_000), true)]
#[case::same_timestamp(true, 9_000_000, dec!(200_000), true)]
#[case::later_fill(true, 10_000_000, dec!(200_000), true)]
fn test_reconcile_order_report_does_not_double_snapshot_position(
    mut execution_engine: ExecutionEngine,
    #[case] reconciliation_opened: bool,
    #[case] replay_ts_event: u64,
    #[case] expected_qty: Decimal,
    #[case] expected_replay_on_position: bool,
    #[values(false, true)] existing_order: bool,
    #[values(None, Some(0), Some(70_000), Some(100_000))] companion_qty: Option<u64>,
) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-REPLAY");
    let venue_order_id = VenueOrderId::from("V-REPLAY");
    let trade_id = TradeId::from("T-REPLAY");
    let tags = reconciliation_opened.then(|| vec![Ustr::from(RECONCILIATION_ORDER_TAG)]);
    let opening_client_order_id = open_external_audusd_position(&mut execution_engine, tags);
    let mut report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(100_000),
        Quantity::from(0),
    );

    if existing_order {
        execution_engine.reconcile_order_status_report(&report);
    }

    report.order_status = OrderStatus::Filled;
    report.filled_qty = Quantity::from(100_000);
    report.ts_last = UnixNanos::from(replay_ts_event);
    let has_companion = companion_qty.is_some_and(|qty| qty > 0);

    let replay = if let Some(companion_qty) = companion_qty {
        let fills = (companion_qty > 0)
            .then(|| {
                let mut fill = create_fill_report(
                    instrument.id(),
                    Some(client_order_id),
                    venue_order_id,
                    trade_id,
                    Quantity::from(companion_qty),
                    Price::from("1.00000"),
                );
                fill.ts_event = UnixNanos::from(replay_ts_event);
                fill.commission = Money::from("1.23 USD");
                fill
            })
            .into_iter()
            .collect();

        ExecutionReport::OrderWithFills(Box::new(report), fills)
    } else {
        ExecutionReport::Order(Box::new(report))
    };

    execution_engine.reconcile_execution_report(&replay);
    execution_engine.reconcile_execution_report(&replay);

    let cache = execution_engine.cache().borrow();
    let replay_order = cache.order(&client_order_id).unwrap();
    let positions = cache.positions_open(None, Some(&instrument.id()), None, None, None);

    let expected_fills = if companion_qty == Some(70_000) { 2 } else { 1 };

    assert_eq!(replay_order.status(), OrderStatus::Filled);
    assert_eq!(replay_order.filled_qty(), Quantity::from(100_000));
    assert_eq!(replay_order.trade_ids().len(), expected_fills);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].opening_order_id, opening_client_order_id);
    assert_eq!(positions[0].signed_decimal_qty(), expected_qty);
    assert_eq!(
        positions[0].trade_ids.len(),
        1 + usize::from(expected_replay_on_position) * expected_fills,
    );

    if has_companion {
        assert!(replay_order.trade_ids().iter().any(|id| **id == trade_id));
        assert_eq!(
            replay_order.commissions().get(&Currency::USD()).copied(),
            Some(Money::from("1.23 USD")),
        );
        assert_eq!(
            positions[0].trade_ids.contains(&trade_id),
            expected_replay_on_position,
        );
    }
}

#[rstest]
#[case::new_hedge(None)]
#[case::explicit_hedge(Some(PositionId::from("P-OTHER")))]
fn test_reconcile_order_report_applies_fill_to_other_hedge(
    mut execution_engine: ExecutionEngine,
    #[case] venue_position_id: Option<PositionId>,
) {
    let instrument = audusd_sim();
    open_external_audusd_position(
        &mut execution_engine,
        Some(vec![Ustr::from(RECONCILIATION_ORDER_TAG)]),
    );
    execution_engine.register_oms_type(StrategyId::external(), OmsType::Hedging);
    let client_order_id = ClientOrderId::from("O-OTHER-HEDGE");
    let mut report = create_order_status_report(
        Some(client_order_id),
        VenueOrderId::from("V-OTHER-HEDGE"),
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    );
    report.venue_position_id = venue_position_id;
    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let positions = cache.positions_open(None, Some(&instrument.id()), None, None, None);
    let other = positions
        .iter()
        .find(|position| position.opening_order_id == client_order_id)
        .unwrap();

    assert_eq!(positions.len(), 2);
    assert_eq!(other.signed_decimal_qty(), dec!(100_000));
    assert_eq!(other.trade_ids.len(), 1);

    if let Some(venue_position_id) = venue_position_id {
        assert_eq!(other.id, venue_position_id);
    }
}

#[rstest]
fn test_reconcile_order_report_preserves_snapshot_for_hedge_reduction(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    open_external_audusd_position(
        &mut execution_engine,
        Some(vec![Ustr::from(RECONCILIATION_ORDER_TAG)]),
    );
    execution_engine.register_oms_type(StrategyId::external(), OmsType::Hedging);
    let client_order_id = ClientOrderId::from("O-HEDGE-REDUCE");
    let mut report = create_order_status_report(
        Some(client_order_id),
        VenueOrderId::from("V-HEDGE-REDUCE"),
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(25_000),
        Quantity::from(25_000),
    );
    report.order_side = OrderSide::Sell.into();
    report.reduce_only = true;
    report.order_status = OrderStatus::Accepted;
    report.filled_qty = Quantity::from(0);
    execution_engine.reconcile_order_status_report(&report);
    let mut fill = build_order_filled(
        TraderId::test_default(),
        StrategyId::external(),
        instrument.id(),
        client_order_id,
        report.venue_order_id,
        report.account_id,
        TradeId::from("T-HEDGE-REDUCE"),
        OrderSide::Sell,
        OrderType::Limit,
        Quantity::from(25_000),
        Price::from("1.00000"),
        instrument.quote_currency(),
        LiquiditySide::Taker,
        None,
        None,
    );
    fill.reconciliation = true;
    assert_eq!(execution_engine.reconciliation_position_id(&fill), None);

    report.order_status = OrderStatus::Filled;
    report.filled_qty = Quantity::from(25_000);
    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let positions = cache.positions_open(None, Some(&instrument.id()), None, None, None);

    assert_eq!(
        cache.order(&client_order_id).unwrap().filled_qty(),
        Quantity::from(25_000)
    );
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].signed_decimal_qty(), dec!(100_000));
    assert_eq!(positions[0].trade_ids.len(), 1);
}

#[rstest]
fn test_snapshot_position_does_not_suppress_live_fill(mut execution_engine: ExecutionEngine) {
    let instrument = audusd_sim();
    open_external_audusd_position(
        &mut execution_engine,
        Some(vec![Ustr::from(RECONCILIATION_ORDER_TAG)]),
    );
    let client_order_id = ClientOrderId::from("O-LIVE");
    let venue_order_id = VenueOrderId::from("V-LIVE");
    let accepted = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(25_000),
        Quantity::from(0),
    );
    execution_engine.reconcile_order_status_report(&accepted);
    let mut fill = build_order_filled(
        TraderId::test_default(),
        StrategyId::external(),
        instrument.id(),
        client_order_id,
        venue_order_id,
        AccountId::test_default(),
        TradeId::from("T-LIVE"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from(25_000),
        Price::from("1.00000"),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        None,
    );
    fill.ts_event = UnixNanos::from(1_000_000);
    fill.reconciliation = false;
    execution_engine.process(&OrderEventAny::Filled(fill));

    let cache = execution_engine.cache().borrow();
    let positions = cache.positions_open(None, Some(&instrument.id()), None, None, None);

    assert_eq!(
        cache.order(&client_order_id).unwrap().status(),
        OrderStatus::Filled
    );
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].signed_decimal_qty(), dec!(125_000));
    assert!(positions[0].trade_ids.contains(&TradeId::from("T-LIVE")));
}

#[rstest]
fn test_reconcile_netting_snapshot_covers_other_strategy(
    mut execution_engine: ExecutionEngine,
    #[values("fill", "status", "bundle")] report_kind: &str,
) {
    let instrument = audusd_sim();
    let opening = open_external_audusd_position(
        &mut execution_engine,
        Some(vec![Ustr::from(RECONCILIATION_ORDER_TAG)]),
    );
    let strategy = StrategyId::from("OTHER-001");
    let client_order_id = ClientOrderId::from("O-OTHER-STRATEGY");
    let venue_order_id = VenueOrderId::from("V-OTHER-STRATEGY");
    execution_engine.register_oms_type(strategy, OmsType::Netting);
    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(TraderId::test_default())
        .strategy_id(strategy)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(25_000))
        .price(Price::from("1.00000"))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, true)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(
        &order,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        venue_order_id,
    ));
    let status = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(25_000),
        Quantity::from(25_000),
    );
    let fill = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-OTHER-STRATEGY"),
        Quantity::from(25_000),
        Price::from("1.00000"),
    );

    let report = match report_kind {
        "fill" => ExecutionReport::Fill(Box::new(fill)),
        "status" => ExecutionReport::Order(Box::new(status)),
        "bundle" => ExecutionReport::OrderWithFills(Box::new(status), vec![fill]),
        _ => unreachable!(),
    };

    execution_engine.reconcile_execution_report(&report);

    let cache = execution_engine.cache().borrow();
    let positions = cache.positions_open(
        None,
        Some(&instrument.id()),
        None,
        Some(&AccountId::test_default()),
        None,
    );
    assert_eq!(
        cache.order(&client_order_id).unwrap().filled_qty(),
        Quantity::from(25_000)
    );
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].opening_order_id, opening);
    assert_eq!(positions[0].signed_decimal_qty(), dec!(100_000));
}

#[rstest]
fn test_snapshot_reopen_keeps_prior_reconciliation_fill_correctable() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = ExecutionEngine::new(
        clock,
        cache,
        Some(ExecutionEngineConfig {
            carry_replay_events_on_reopen: true,
            ..Default::default()
        }),
    );

    let instrument = audusd_sim();
    setup_netting_snapshot_engine(&mut engine, &instrument);

    for (index, (client_order_id, venue_order_id, trade_id, side)) in [
        ("O-PRIOR", "V-PRIOR", "T-PRIOR", OrderSide::Buy),
        (
            "O-PRIOR-CLOSE",
            "V-PRIOR-CLOSE",
            "T-PRIOR-CLOSE",
            OrderSide::Sell,
        ),
        (
            "O-SNAPSHOT-REOPEN",
            "V-SNAPSHOT-REOPEN",
            "T-SNAPSHOT-REOPEN",
            OrderSide::Buy,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let client_order_id = ClientOrderId::from(client_order_id);
        let venue_order_id = VenueOrderId::from(venue_order_id);
        let mut builder = OrderTestBuilder::new(OrderType::Market);
        builder
            .trader_id(TraderId::test_default())
            .strategy_id(StrategyId::test_default())
            .instrument_id(instrument.id())
            .client_order_id(client_order_id)
            .side(side)
            .quantity(Quantity::from(100_000));

        if index == 2 {
            builder.tags(vec![Ustr::from(RECONCILIATION_ORDER_TAG)]);
        }

        let order = builder.build();
        engine
            .cache()
            .borrow_mut()
            .add_order(order.clone(), None, None, true)
            .unwrap();
        engine.process(&TestOrderEventStubs::submitted(
            &order,
            AccountId::test_default(),
        ));
        engine.process(&TestOrderEventStubs::accepted(
            &order,
            AccountId::test_default(),
            venue_order_id,
        ));
        let mut fill = build_order_filled(
            order.trader_id(),
            order.strategy_id(),
            instrument.id(),
            client_order_id,
            venue_order_id,
            AccountId::test_default(),
            TradeId::from(trade_id),
            side,
            OrderType::Market,
            Quantity::from(100_000),
            Price::from("1.00000"),
            instrument.quote_currency(),
            LiquiditySide::Taker,
            None,
            None,
        );
        fill.ts_event = UnixNanos::from((index as u64 + 1) * 1_000_000);
        fill.reconciliation = true;
        engine.process(&OrderEventAny::Filled(fill));
    }

    let voided =
        build_fill_void_from_cached_fill(&engine, "O-PRIOR", "T-PRIOR", Quantity::from(40_000));
    engine.process(&voided);

    let cache = engine.cache().borrow();
    let positions = cache.positions_open(None, Some(&instrument.id()), None, None, None);
    assert_eq!(
        cache
            .order(&ClientOrderId::from("O-PRIOR"))
            .unwrap()
            .filled_qty(),
        Quantity::from(60_000)
    );
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].signed_decimal_qty(), dec!(60_000));
    assert_eq!(positions[0].fill_voids.len(), 1);
}

#[rstest]
#[case::private(false, false, 1_000_000, dec!(200_000), true)]
#[case::covered_reconciliation(true, false, 1_000_000, dec!(100_000), false)]
#[case::uncovered_reconciliation(true, false, 10_000_000, dec!(200_000), true)]
#[case::order_only_projection(true, true, 1_000_000, dec!(100_000), false)]
fn test_process_fill_after_snapshot_respects_reconciliation_flag(
    mut execution_engine: ExecutionEngine,
    #[case] reconciliation: bool,
    #[case] project_order_only: bool,
    #[case] fill_ts: u64,
    #[case] expected_qty: Decimal,
    #[case] expected_trade_on_position: bool,
) {
    let instrument = audusd_sim();
    open_external_audusd_position(
        &mut execution_engine,
        Some(vec![Ustr::from(RECONCILIATION_ORDER_TAG)]),
    );
    let account_id = AccountId::test_default();
    let venue_order_id = VenueOrderId::from("PERM-2");
    let trade_id = TradeId::from("T-AFTER-SNAPSHOT");
    let parent_id = ClientOrderId::from("O-AFTER-SNAPSHOT");
    let child_id = ClientOrderId::from("O-SNAPSHOT-EXIT");
    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(TraderId::test_default())
        .strategy_id(StrategyId::external())
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .parent_order_id(parent_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from("0.90000"))
        .emulation_trigger(TriggerType::BidAsk)
        .build();

    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache
            .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
            .unwrap();
        cache.add_order(child, None, None, false).unwrap();
    }

    execution_engine.process(&TestOrderEventStubs::submitted(&order, account_id));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        account_id,
        venue_order_id,
    ));
    let mut fill = build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        venue_order_id,
        account_id,
        trade_id,
        OrderSide::Buy,
        OrderType::Market,
        Quantity::from(100_000),
        Price::from("1.00000"),
        instrument.quote_currency(),
        LiquiditySide::Taker,
        None,
        None,
    );
    fill.reconciliation = reconciliation;
    fill.ts_event = UnixNanos::from(fill_ts);
    if project_order_only {
        execution_engine.project_reconciliation_fill(&fill);
    } else {
        execution_engine.process(&OrderEventAny::Filled(fill));
    }

    let cache = execution_engine.cache().borrow();
    let recovered = cache.order(&order.client_order_id()).unwrap();
    let positions = cache.positions_open(None, Some(&instrument.id()), None, None, None);
    assert_eq!(recovered.status(), OrderStatus::Filled);
    assert_eq!(recovered.filled_qty(), Quantity::from(100_000));
    assert_eq!(recovered.trade_ids(), vec![&trade_id]);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].signed_decimal_qty(), expected_qty);
    assert_eq!(
        positions[0].trade_ids.contains(&trade_id),
        expected_trade_on_position
    );

    let OrderEventAny::Filled(fill) = recovered.last_event() else {
        unreachable!()
    };

    let covering_fill_id = fill
        .info
        .as_ref()
        .and_then(|info| info.get(&Ustr::from("nautilus.snapshot_covering_fill_id")));

    let expected_covering_fill_id = match (reconciliation, expected_trade_on_position) {
        (true, false) if !project_order_only => {
            Some(Ustr::from(positions[0].events[0].event_id.as_str()))
        }
        (true, _) => Some(Ustr::from("")),
        (false, _) => None,
    };

    assert_eq!(covering_fill_id.copied(), expected_covering_fill_id);
}

#[rstest]
#[case::other_instrument(gbpusd_sim(), AccountId::test_default())]
#[case::other_account(audusd_sim(), AccountId::from("SIM-002"))]
fn test_reconcile_fill_report_applies_earlier_fill_outside_reconciled_position(
    mut execution_engine: ExecutionEngine,
    #[case] instrument: CurrencyPair,
    #[case] account_id: AccountId,
) {
    let reconciled_client_order_id = open_external_audusd_position(
        &mut execution_engine,
        Some(vec![Ustr::from(RECONCILIATION_ORDER_TAG)]),
    );
    let strategy_id = StrategyId::from("S-002");
    let client_order_id = ClientOrderId::from("O-OTHER-1");
    let venue_order_id = VenueOrderId::from("PERM-3");
    let trade_id = TradeId::from("T-OTHER");
    {
        let mut cache = execution_engine.cache().borrow_mut();
        cache
            .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
            .unwrap();
        cache
            .add_account(cash_account_for(account_id).into())
            .unwrap();
    }

    execution_engine.register_oms_type(strategy_id, OmsType::Netting);

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(TraderId::test_default())
        .strategy_id(strategy_id)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    execution_engine.process(&submitted);
    let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
    execution_engine.process(&accepted);

    // Predates the reconciled AUD/USD position opened at 9_000_000
    let report = create_fill_report_with_account(
        account_id,
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        trade_id,
        Quantity::from(100_000),
        Price::from("1.00000"),
    );
    execution_engine.reconcile_fill_report(&report);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    let positions = cache.positions_open(None, None, None, None, None);
    let reconciled = positions
        .iter()
        .find(|position| position.opening_order_id == reconciled_client_order_id)
        .unwrap();
    let applied = positions
        .iter()
        .find(|position| position.opening_order_id == client_order_id)
        .unwrap();

    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(positions.len(), 2);
    assert_eq!(reconciled.signed_decimal_qty(), dec!(100_000));
    assert_eq!(applied.instrument_id, instrument.id());
    assert_eq!(applied.account_id, account_id);
    assert_eq!(applied.signed_decimal_qty(), dec!(100_000));
    assert!(applied.trade_ids.contains(&trade_id));
}

#[rstest]
#[case::long(PositionSide::Long, "LONG")]
#[case::short(PositionSide::Short, "SHORT")]
fn test_reconcile_position_report_hedging_mode_position_not_found(
    mut execution_engine: ExecutionEngine,
    #[case] side: PositionSide,
    #[case] suffix: &str,
) {
    capture_reconciliation_logs();
    let instrument = audusd_sim();
    let venue_position_id = PositionId::new(format!("{}-{suffix}", instrument.id()));

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let report = create_position_report(
        instrument.id(),
        side,
        Quantity::from(100_000),
        Some(venue_position_id),
    );

    execution_engine.reconcile_position_report(&report);

    assert_eq!(
        take_reconciliation_logs(),
        vec![(
            Level::Error,
            format!("Cannot reconcile position: {venue_position_id} not found in cache"),
        )],
    );
    assert_eq!(
        execution_engine
            .cache()
            .borrow()
            .positions_total_count(None, None, None, None, None),
        0
    );
}

#[rstest]
#[case::flat_long(PositionSide::Flat, "LONG")]
#[case::flat_short(PositionSide::Flat, "SHORT")]
#[case::long_zero(PositionSide::Long, "LONG")]
#[case::short_zero(PositionSide::Short, "SHORT")]
fn test_reconcile_position_report_hedging_uncached_zero_quantity(
    mut execution_engine: ExecutionEngine,
    #[case] side: PositionSide,
    #[case] suffix: &str,
) {
    capture_reconciliation_logs();
    let instrument = audusd_sim();
    let venue_position_id = PositionId::new(format!("{}-{suffix}", instrument.id()));
    let report = create_position_report(
        instrument.id(),
        side,
        Quantity::from(0),
        Some(venue_position_id),
    );
    let topic = MessagingSwitchboard::reconciliation_raw_position_status_report_topic();
    let pattern = topic.into();
    let (handler, saver) = get_any_saving_handler::<PositionStatusReport>(None);
    msgbus::subscribe_any(pattern, handler.clone(), None);

    execution_engine.reconcile_position_report(&report);
    execution_engine.reconcile_position_report(&report);

    msgbus::unsubscribe_any(pattern, &handler);

    assert_eq!(take_reconciliation_logs(), Vec::<(Level, String)>::new());
    assert_eq!(saver.get_messages(), vec![report.clone(), report]);
    assert_eq!(
        execution_engine
            .cache()
            .borrow()
            .positions_total_count(None, None, None, None, None),
        0
    );
}

#[rstest]
#[case::long(PositionSide::Long, "1")]
#[case::short(PositionSide::Short, "-1")]
fn test_reconcile_position_report_hedging_cached_open_reported_flat(
    mut execution_engine: ExecutionEngine,
    #[case] side: PositionSide,
    #[case] signed_qty: &str,
) {
    let instrument = audusd_sim();
    let position = if side == PositionSide::Long {
        stub_position_long(instrument.clone())
    } else {
        stub_position_short(instrument.clone())
    };
    execution_engine
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();
    let report = create_position_report(
        instrument.id(),
        PositionSide::Flat,
        Quantity::from(0),
        Some(position.id),
    );
    capture_reconciliation_logs();

    execution_engine.reconcile_position_report(&report);

    let cached_position = execution_engine
        .cache()
        .borrow()
        .position_owned(&position.id)
        .unwrap();

    assert_eq!(
        take_reconciliation_logs(),
        vec![(
            Level::Error,
            format!(
                "Position mismatch for {} {}: cached={signed_qty}, venue=0",
                instrument.id(),
                position.id
            ),
        )],
    );
    assert_eq!(
        serde_json::to_value(&cached_position).unwrap(),
        serde_json::to_value(&position).unwrap(),
    );
}

thread_local! {
    static RECONCILIATION_LOGS: RefCell<Vec<(Level, String)>> = const { RefCell::new(Vec::new()) };
}

#[rstest]
fn test_open_position_persistence_failure_still_publishes_event() {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (database, control) = FailNthAddOrderDatabase::create();
    control.set_fail_add_position(true);
    let cache = Rc::new(RefCell::new(Cache::new(None, Some(Box::new(database)))));
    let mut execution_engine =
        ExecutionEngine::new(Rc::new(RefCell::new(VirtualClock::new())), cache, None);
    let instrument = audusd_sim();
    let account_id = AccountId::test_default();
    let strategy_id = StrategyId::test_default();
    let position_id = PositionId::new(format!("{}-{strategy_id}", instrument.id));
    register_stub_client(
        &mut execution_engine,
        account_id,
        &instrument,
        OmsType::Netting,
    );

    let order = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-OPEN-FAIL"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let (received, handler) = capture_position_events();
    process_position_fill(
        &mut execution_engine,
        &order,
        &instrument,
        account_id,
        "V-OPEN-FAIL",
        "T-OPEN-FAIL",
        position_id,
    );

    msgbus::unsubscribe_position_events("events.position.*".into(), &handler);
    let cache = execution_engine.cache().borrow();
    let position = cache.position(&position_id).unwrap();
    let order = cache.order(&order.client_order_id()).unwrap();

    let OrderEventAny::Filled(fill) = order.last_event() else {
        panic!("expected cached fill");
    };

    let received = received.borrow();
    assert_eq!(position.quantity, Quantity::from(100_000));
    assert_eq!(position.opening_order_id, order.client_order_id());
    assert_eq!(received.len(), 1);

    let PositionEvent::PositionOpened(opened) = &received[0] else {
        panic!("expected position opened event");
    };

    assert_eq!(
        opened,
        &PositionOpened::create(&position, fill, opened.event_id, UnixNanos::default())
    );
}

#[rstest]
fn test_reopen_position_persistence_failure_still_publishes_event() {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let (database, control) = FailNthAddOrderDatabase::create();
    let cache = Rc::new(RefCell::new(Cache::new(None, Some(Box::new(database)))));
    let mut execution_engine =
        ExecutionEngine::new(Rc::new(RefCell::new(VirtualClock::new())), cache, None);
    let instrument = audusd_sim();
    let account_id = AccountId::test_default();
    let strategy_id = StrategyId::test_default();
    let position_id = PositionId::new(format!("{}-{strategy_id}", instrument.id));
    register_stub_client(
        &mut execution_engine,
        account_id,
        &instrument,
        OmsType::Netting,
    );

    let open_order = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-REOPEN-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    process_position_fill(
        &mut execution_engine,
        &open_order,
        &instrument,
        account_id,
        "V-REOPEN-1",
        "T-REOPEN-1",
        position_id,
    );
    let close_order = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-REOPEN-2"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .build();
    process_position_fill(
        &mut execution_engine,
        &close_order,
        &instrument,
        account_id,
        "V-REOPEN-2",
        "T-REOPEN-2",
        position_id,
    );
    control.set_fail_add_position(true);

    let reopen_order = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-REOPEN-3"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let (received, handler) = capture_position_events();
    process_position_fill(
        &mut execution_engine,
        &reopen_order,
        &instrument,
        account_id,
        "V-REOPEN-3",
        "T-REOPEN-3",
        position_id,
    );

    msgbus::unsubscribe_position_events("events.position.*".into(), &handler);
    let cache = execution_engine.cache().borrow();
    let position = cache.position(&position_id).unwrap();
    let order = cache.order(&reopen_order.client_order_id()).unwrap();

    let OrderEventAny::Filled(fill) = order.last_event() else {
        panic!("expected cached fill");
    };

    let received = received.borrow();
    assert_eq!(position.quantity, Quantity::from(100_000));
    assert_eq!(position.opening_order_id, reopen_order.client_order_id());
    assert_eq!(received.len(), 1);

    let PositionEvent::PositionOpened(opened) = &received[0] else {
        panic!("expected position opened event");
    };

    assert_eq!(
        opened,
        &PositionOpened::create(&position, fill, opened.event_id, UnixNanos::default())
    );
}

fn process_position_fill(
    execution_engine: &mut ExecutionEngine,
    order: &OrderAny,
    instrument: &CurrencyPair,
    account_id: AccountId,
    venue_order_id: &str,
    trade_id: &str,
    position_id: PositionId,
) {
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(order, account_id));
    execution_engine.process(&TestOrderEventStubs::accepted(
        order,
        account_id,
        VenueOrderId::from(venue_order_id),
    ));
    let cached_order = cached_order_or(execution_engine, order);
    execution_engine.process(&TestOrderEventStubs::filled(
        &cached_order,
        &instrument.clone().into(),
        Some(TradeId::new(trade_id)),
        Some(position_id),
        None,
        None,
        None,
        None,
        None,
        Some(account_id),
    ));
}

fn capture_reconciliation_logs() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        log::set_logger(&ReconciliationLogCapture).expect("test logger already installed");
        log::set_max_level(LevelFilter::Warn);
    });
    RECONCILIATION_LOGS.with_borrow_mut(Vec::clear);
}

fn take_reconciliation_logs() -> Vec<(Level, String)> {
    RECONCILIATION_LOGS.with_borrow_mut(std::mem::take)
}

struct ReconciliationLogCapture;

impl Log for ReconciliationLogCapture {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= Level::Warn
            && matches!(
                metadata.target(),
                "nautilus_execution::engine" | "nautilus_execution::reconciliation::positions"
            )
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            RECONCILIATION_LOGS.with_borrow_mut(|messages| {
                messages.push((record.level(), record.args().to_string()));
            });
        }
    }

    fn flush(&self) {}
}

#[rstest]
fn test_reconcile_execution_mass_status_empty(mut execution_engine: ExecutionEngine) {
    let mass_status = ExecutionMassStatus::new(
        ClientId::from("SIM"),
        AccountId::test_default(),
        Venue::from("SIM"),
        UnixNanos::from(1_000_000),
        None,
    );

    execution_engine.reconcile_execution_mass_status(&mass_status);

    assert_eq!(execution_engine.report_count(), 1);

    execution_engine.reset();
    execution_engine
        .reconcile_execution_report(&ExecutionReport::MassStatus(Box::new(mass_status)));

    assert_eq!(execution_engine.report_count(), 1);
}

#[rstest]
fn test_reconcile_execution_mass_status_with_order_reports(mut execution_engine: ExecutionEngine) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&submitted);

    let accepted = TestOrderEventStubs::accepted(&order, AccountId::test_default(), venue_order_id);
    execution_engine.process(&accepted);

    let order_report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Canceled,
        Quantity::from(100_000),
        Quantity::from(0),
    );

    let mut mass_status = ExecutionMassStatus::new(
        ClientId::from("SIM"),
        AccountId::test_default(),
        Venue::from("SIM"),
        UnixNanos::from(1_000_000),
        None,
    );
    mass_status.add_order_reports(vec![order_report]);

    execution_engine.reconcile_execution_mass_status(&mass_status);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.status(), OrderStatus::Canceled);
}

#[rstest]
#[case::client_id(true)]
#[case::venue_id(false)]
fn test_reconcile_execution_mass_status_corrects_fills_without_new_trades(
    mut execution_engine: ExecutionEngine,
    #[case] include_client_id: bool,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let venue_order_id = VenueOrderId::from("V-001");
    let initial_fill = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        client_order_id,
        venue_order_id,
        AccountId::test_default(),
        TradeId::from("T-SNAPSHOT"),
        order.order_side(),
        order.order_type(),
        Quantity::from(80_000),
        Price::from("1.00000"),
        instrument.quote_currency(),
        LiquiditySide::Taker,
        None,
        None,
    ));
    execution_engine.process(&initial_fill);
    let mut report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::PartiallyFilled,
        Quantity::from(100_000),
        Quantity::from(80_000),
    );
    report.avg_px = Some(dec!(1.00000));
    report.order_type = order.order_type();
    report.client_order_id = include_client_id.then_some(client_order_id);
    report.filled_qty = Quantity::from(60_000);
    execution_engine.reconcile_order_status_report(&report);
    assert_eq!(
        execution_engine
            .cache()
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .filled_qty(),
        Quantity::from(80_000),
    );

    let mut mass_status = ExecutionMassStatus::new(
        ClientId::from("SIM"),
        AccountId::test_default(),
        Venue::from("SIM"),
        UnixNanos::from(2_000_000),
        None,
    );
    mass_status.add_order_reports(vec![report]);
    execution_engine.reconcile_execution_mass_status(&mass_status);
    execution_engine.reconcile_execution_mass_status(&mass_status);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();

    let voids = order
        .events()
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::FillVoided(event) => Some(event),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(order.quantity(), Quantity::from(100_000));
    assert_eq!(order.filled_qty(), Quantity::from(60_000));
    assert_eq!(order.leaves_qty(), Quantity::from(40_000));
    let positions = cache.positions_open(None, Some(&instrument.id()), None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from(60_000));
    assert_eq!(positions[0].side, PositionSide::Long);
    assert_eq!(positions[0].fill_voids.len(), 1);
    assert_eq!(voids.len(), 1);
    assert_eq!(voids[0].voided_qty, Quantity::from(20_000));
    assert_eq!(voids[0].last_px, Price::from("1.00000"));
}

#[rstest]
#[case::older(99, 60_000)]
#[case::equal(100, 80_000)]
#[case::newer(101, 80_000)]
fn test_reconcile_execution_mass_status_respects_snapshot_start(
    mut execution_engine: ExecutionEngine,
    #[case] fill_ts: u64,
    #[case] expected_qty: u64,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let venue_order_id = VenueOrderId::from("V-001");
    let mut initial_fill = build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        client_order_id,
        venue_order_id,
        AccountId::test_default(),
        TradeId::from("T-SNAPSHOT"),
        order.order_side(),
        order.order_type(),
        Quantity::from(80_000),
        Price::from("1.00000"),
        instrument.quote_currency(),
        LiquiditySide::Taker,
        None,
        None,
    );
    initial_fill.ts_init = UnixNanos::from(fill_ts);
    initial_fill.ts_event = UnixNanos::from(9_000_000);
    execution_engine.process(&OrderEventAny::Filled(initial_fill));
    let mut report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::PartiallyFilled,
        Quantity::from(100_000),
        Quantity::from(80_000),
    );
    report.avg_px = Some(dec!(1.00000));
    report.order_type = order.order_type();
    report.client_order_id = None;
    report.filled_qty = Quantity::from(60_000);
    execution_engine.reconcile_order_status_report(&report);
    assert_eq!(
        execution_engine
            .cache()
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .filled_qty(),
        Quantity::from(80_000),
    );

    let mut mass_status = ExecutionMassStatus::new(
        ClientId::from("SIM"),
        AccountId::test_default(),
        Venue::from("SIM"),
        UnixNanos::from(100),
        None,
    );
    mass_status.add_order_reports(vec![report]);
    execution_engine.reconcile_execution_mass_status(&mass_status);
    execution_engine.reconcile_execution_mass_status(&mass_status);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();

    let voids = order
        .events()
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::FillVoided(event) => Some(event),
            _ => None,
        })
        .count();

    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(order.quantity(), Quantity::from(100_000));
    assert_eq!(order.filled_qty(), Quantity::from(expected_qty));
    assert_eq!(order.leaves_qty(), Quantity::from(100_000 - expected_qty));
    let positions = cache.positions_open(None, Some(&instrument.id()), None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from(expected_qty));
    assert_eq!(positions[0].side, PositionSide::Long);
    assert_eq!(positions[0].fill_voids.len(), usize::from(fill_ts < 100));
    assert_eq!(voids, usize::from(fill_ts < 100));
}

#[rstest]
#[case::partial(20_000)]
#[case::full(80_000)]
fn test_reconcile_execution_mass_status_preserves_newer_fill_void(
    mut execution_engine: ExecutionEngine,
    #[case] voided_qty: u64,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let venue_order_id = VenueOrderId::from("V-001");
    let mut initial_fill = build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        client_order_id,
        venue_order_id,
        AccountId::test_default(),
        TradeId::from("T-SNAPSHOT"),
        order.order_side(),
        order.order_type(),
        Quantity::from(80_000),
        Price::from("1.00000"),
        instrument.quote_currency(),
        LiquiditySide::Taker,
        None,
        None,
    );
    initial_fill.ts_init = UnixNanos::from(50);
    initial_fill.ts_event = UnixNanos::from(9_000_000);
    execution_engine.process(&OrderEventAny::Filled(initial_fill));
    let mut correction = build_fill_void_from_cached_fill(
        &execution_engine,
        client_order_id.as_str(),
        "T-SNAPSHOT",
        Quantity::from(voided_qty),
    );

    if let OrderEventAny::FillVoided(event) = &mut correction {
        event.ts_init = UnixNanos::from(101);
        event.is_reopened = true;
    }

    execution_engine.process(&correction);
    let mut report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::PartiallyFilled,
        Quantity::from(100_000),
        Quantity::from(80_000),
    );
    report.avg_px = Some(dec!(1.00000));
    report.order_type = order.order_type();
    report.client_order_id = None;

    let mut mass_status = ExecutionMassStatus::new(
        ClientId::from("SIM"),
        AccountId::test_default(),
        Venue::from("SIM"),
        UnixNanos::from(100),
        None,
    );
    mass_status.add_order_reports(vec![report]);
    execution_engine.reconcile_execution_mass_status(&mass_status);
    execution_engine.reconcile_execution_mass_status(&mass_status);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.filled_qty(), Quantity::from(80_000 - voided_qty));
    assert_eq!(order.leaves_qty(), Quantity::from(20_000 + voided_qty));
    assert_eq!(
        order
            .events()
            .into_iter()
            .filter(|event| matches!(event, OrderEventAny::FillVoided(_)))
            .count(),
        1
    );
}

#[rstest]
#[case::client_id(true)]
#[case::venue_id(false)]
fn test_reconcile_execution_mass_status_delivers_trades_with_stale_order_snapshot(
    mut execution_engine: ExecutionEngine,
    #[case] include_client_id: bool,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let venue_order_id = VenueOrderId::from("V-001");
    let mut initial_fill = build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        client_order_id,
        venue_order_id,
        AccountId::test_default(),
        TradeId::from("T-SNAPSHOT"),
        order.order_side(),
        order.order_type(),
        Quantity::from(80_000),
        Price::from("1.00000"),
        instrument.quote_currency(),
        LiquiditySide::Taker,
        None,
        None,
    );
    initial_fill.ts_init = UnixNanos::from(101);
    initial_fill.ts_event = UnixNanos::from(9_000_000);
    execution_engine.process(&OrderEventAny::Filled(initial_fill));
    let mut report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::PartiallyFilled,
        Quantity::from(100_000),
        Quantity::from(80_000),
    );
    report.avg_px = Some(dec!(1.00000));
    report.order_type = order.order_type();
    report.client_order_id = include_client_id.then_some(client_order_id);
    report.filled_qty = Quantity::from(60_000);
    execution_engine.reconcile_order_status_report(&report);
    assert_eq!(
        execution_engine
            .cache()
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .filled_qty(),
        Quantity::from(80_000),
    );

    let mut mass_status = ExecutionMassStatus::new(
        ClientId::from("SIM"),
        AccountId::test_default(),
        Venue::from("SIM"),
        UnixNanos::from(100),
        None,
    );
    let duplicate = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-SNAPSHOT"),
        Quantity::from(80_000),
        Price::from("1.00000"),
    );
    let additional = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-ADDITIONAL"),
        Quantity::from(10_000),
        Price::from("1.00000"),
    );
    mass_status.add_fill_reports(vec![duplicate, additional]);
    let raw_topic = MessagingSwitchboard::reconciliation_raw_order_status_report_topic();
    let pattern: msgbus::MStr<msgbus::Pattern> = raw_topic.into();
    let (handler, saver) = get_any_saving_handler::<OrderStatusReport>(None);
    msgbus::subscribe_any(pattern, handler.clone(), None);
    mass_status.add_order_reports(vec![report.clone()]);
    execution_engine.reconcile_execution_mass_status(&mass_status);
    execution_engine.reconcile_execution_mass_status(&mass_status);

    msgbus::unsubscribe_any(pattern, &handler);
    assert_eq!(saver.get_messages(), vec![report.clone(), report.clone()]);
    {
        let cache = execution_engine.cache().borrow();
        let order = cache.order(&client_order_id).unwrap();

        let voids = order
            .events()
            .into_iter()
            .filter_map(|event| match event {
                OrderEventAny::FillVoided(event) => Some(event),
                _ => None,
            })
            .count();

        assert_eq!(order.status(), OrderStatus::PartiallyFilled);
        assert_eq!(order.quantity(), Quantity::from(100_000));
        assert_eq!(order.filled_qty(), Quantity::from(90_000));
        assert_eq!(order.leaves_qty(), Quantity::from(10_000));
        let positions = cache.positions_open(None, Some(&instrument.id()), None, None, None);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, Quantity::from(90_000));
        assert_eq!(positions[0].side, PositionSide::Long);
        assert_eq!(positions[0].fill_voids.len(), 0);
        assert_eq!(voids, 0);
        assert_eq!(positions[0].commissions(), vec![Money::from("0.10 USD")]);
    }

    let mut fresh_status = ExecutionMassStatus::new(
        ClientId::from("SIM"),
        AccountId::test_default(),
        Venue::from("SIM"),
        UnixNanos::from(2_000_000),
        None,
    );
    fresh_status.add_order_reports(vec![report]);
    execution_engine.reconcile_execution_mass_status(&fresh_status);
    let cache = execution_engine.cache().borrow();
    assert_eq!(
        cache.order(&client_order_id).unwrap().filled_qty(),
        Quantity::from(60_000)
    );
    let positions = cache.positions_open(None, Some(&instrument.id()), None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from(60_000));
}

#[rstest]
#[case(OrderStatus::Canceled)]
#[case(OrderStatus::Expired)]
fn test_reconcile_execution_mass_status_applies_real_fill_before_terminal_order_report(
    mut execution_engine: ExecutionEngine,
    #[case] terminal_status: OrderStatus,
) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-MASS-FILL");
    let venue_order_id = VenueOrderId::from("V-MASS-FILL");
    let trade_id = TradeId::from("T-MASS-FILL");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(
        &order,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        venue_order_id,
    ));

    let order_report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        terminal_status,
        Quantity::from(100_000),
        Quantity::from(50_000),
    );
    let fill_report = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        trade_id,
        Quantity::from(50_000),
        Price::from("1.00000"),
    );
    let mut mass_status = ExecutionMassStatus::new(
        ClientId::from("SIM"),
        AccountId::test_default(),
        Venue::from("SIM"),
        UnixNanos::from(1_000_000),
        None,
    );
    mass_status.add_order_reports(vec![order_report]);
    mass_status.add_fill_reports(vec![fill_report]);

    execution_engine.reconcile_execution_mass_status(&mass_status);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.status(), terminal_status);
    assert_eq!(order.filled_qty(), Quantity::from(50_000));
    assert_eq!(order.trade_ids().len(), 1);
    assert_eq!(*order.trade_ids()[0], trade_id);
}

#[rstest]
#[case::partial(OrderStatus::PartiallyFilled, 20, 50, dec!(1.4))]
#[case::filled(OrderStatus::Filled, 120, 150, dec!(1.8))]
fn test_reconcile_mass_status_applies_replacement_alias_fills_before_inference(
    mut execution_engine: ExecutionEngine,
    #[case] status: OrderStatus,
    #[case] child_quantity: u64,
    #[case] cumulative_quantity: u64,
    #[case] average: Decimal,
    #[values(false, true)] parent_label: bool,
    #[values(false, true)] duplicate_parent: bool,
) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-REPLACEMENT-MASS");
    let parent_id = VenueOrderId::from("V-REPLACEMENT-PARENT");
    let current_id = VenueOrderId::from("V-REPLACEMENT-CURRENT");
    let parent_trade = TradeId::from("T-REPLACEMENT-PARENT");
    let child_trade = TradeId::from("T-REPLACEMENT-CURRENT");
    let account_id = AccountId::test_default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(cash_account_for(account_id).into())
        .unwrap();
    let mut restored = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();
    restored
        .apply(TestOrderEventStubs::submitted(&restored, account_id))
        .unwrap();
    restored
        .apply(TestOrderEventStubs::accepted(
            &restored, account_id, parent_id,
        ))
        .unwrap();
    restored
        .apply(OrderEventAny::Updated(build_order_updated(
            restored.trader_id(),
            restored.strategy_id(),
            instrument.id(),
            client_order_id,
            Quantity::from(150),
            Some(current_id),
            Some(account_id),
            Some(Price::from("2.00000")),
            None,
            None,
            false,
        )))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(restored, None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let mut report = create_order_status_report(
        Some(client_order_id),
        current_id,
        instrument.id(),
        status,
        Quantity::from(150),
        Quantity::from(cumulative_quantity),
    );
    report.price = Some(Price::from("2.00000"));
    report.avg_px = Some(average);
    let mut parent_fill = create_fill_report(
        instrument.id(),
        parent_label.then_some(client_order_id),
        parent_id,
        parent_trade,
        Quantity::from(30),
        Price::from("1.00000"),
    );
    parent_fill.commission = Money::from("0.03 USD");
    let mut child_fill = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        current_id,
        child_trade,
        Quantity::from(child_quantity),
        Price::from("2.00000"),
    );
    child_fill.commission = Money::from("0.05 USD");
    child_fill.ts_event = UnixNanos::from(2_000_000);
    child_fill.ts_init = UnixNanos::from(2_000_000);

    let mut mass_status = ExecutionMassStatus::new(
        ClientId::from("SIM"),
        account_id,
        Venue::from("SIM"),
        UnixNanos::from(10_000_000),
        None,
    );
    let mut parent_report = create_order_status_report(
        Some(client_order_id),
        parent_id,
        instrument.id(),
        OrderStatus::Canceled,
        Quantity::from(100),
        Quantity::from(30),
    );
    parent_report.price = Some(Price::from("1.00000"));
    parent_report.avg_px = Some(dec!(1));
    mass_status.add_order_reports(vec![parent_report, report]);
    mass_status.add_fill_reports(if duplicate_parent {
        vec![child_fill, parent_fill.clone(), parent_fill]
    } else {
        vec![child_fill, parent_fill]
    });

    execution_engine.reconcile_execution_mass_status(&mass_status);
    execution_engine.reconcile_execution_mass_status(&mass_status);
    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.quantity(), Quantity::from(150));
    assert_eq!(order.filled_qty(), Quantity::from(cumulative_quantity));
    assert_eq!(order.status(), status);
    assert_eq!(order.venue_order_id(), Some(current_id));
    assert_eq!(order.avg_px(), Some(average));
    assert_eq!(order.trade_ids().len(), 2);
    assert!(order.trade_ids().contains(&&parent_trade));
    assert!(order.trade_ids().contains(&&child_trade));
    assert_eq!(
        order.commissions().get(&Currency::USD()),
        Some(&Money::from("0.08 USD"))
    );

    let fills: Vec<_> = order
        .events()
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect();

    assert_eq!(fills.len(), 2);
    assert_eq!(fills[0].venue_order_id, parent_id);
    assert_eq!(fills[0].trade_id, parent_trade);
    assert_eq!(fills[0].last_qty, Quantity::from(30));
    assert_eq!(fills[0].last_px, Price::from("1.00000"));
    assert_eq!(fills[0].commission, Some(Money::from("0.03 USD")));
    assert_eq!(fills[1].venue_order_id, current_id);
    assert_eq!(fills[1].trade_id, child_trade);
    assert_eq!(fills[1].last_qty, Quantity::from(child_quantity));
    assert_eq!(fills[1].last_px, Price::from("2.00000"));
    assert_eq!(fills[1].commission, Some(Money::from("0.05 USD")));
    let positions = cache.positions_open(None, Some(&instrument.id()), None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from(cumulative_quantity));
    assert_eq!(positions[0].commissions(), vec![Money::from("0.08 USD")]);
}

#[rstest]
fn test_reconcile_execution_mass_status_accepts_submitted_order_before_real_fill(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-MASS-SUBMITTED");
    let venue_order_id = VenueOrderId::from("V-MASS-SUBMITTED");
    let trade_id = TradeId::from("T-MASS-SUBMITTED");
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(
        &order,
        AccountId::test_default(),
    ));
    let order_report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::PartiallyFilled,
        Quantity::from(120_000),
        Quantity::from(100_000),
    );
    let fill_report = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        trade_id,
        Quantity::from(100_000),
        Price::from("1.00000"),
    );
    let mut mass_status = ExecutionMassStatus::new(
        ClientId::from("SIM"),
        AccountId::test_default(),
        Venue::from("SIM"),
        UnixNanos::from(1_000_000),
        None,
    );
    mass_status.add_order_reports(vec![order_report]);
    mass_status.add_fill_reports(vec![fill_report]);

    execution_engine.reconcile_execution_mass_status(&mass_status);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(order.quantity(), Quantity::from(120_000));
    assert_eq!(order.venue_order_id(), Some(venue_order_id));
    assert_eq!(order.trade_ids().len(), 1);
    assert_eq!(*order.trade_ids()[0], trade_id);
}

#[rstest]
fn test_reconcile_execution_mass_status_publishes_skipped_external_fill(
    mut execution_engine: ExecutionEngine,
) {
    // External-order fills are skipped by the per-report reconciliation path
    // (covered by an inferred fill), but they still arrived from the venue and
    // must be captured for forensic replay on the raw FillReport topic.
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let venue_order_id = VenueOrderId::from("V-EXT-FILL");
    let order_report = create_order_status_report(
        None, // no client_order_id triggers external-order creation
        venue_order_id,
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    );
    let fill_report = FillReport::new(
        AccountId::test_default(),
        instrument.id(),
        venue_order_id,
        TradeId::from("T-EXT-FILL"),
        OrderSide::Buy,
        Quantity::from(100_000),
        Price::from("1.00000"),
        Money::new(0.0, Currency::USD()),
        LiquiditySide::Taker,
        None,
        None,
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    );

    let mut mass_status = ExecutionMassStatus::new(
        ClientId::from("SIM"),
        AccountId::test_default(),
        Venue::from("SIM"),
        UnixNanos::from(1_000_000),
        None,
    );
    mass_status.add_order_reports(vec![order_report]);
    mass_status.add_fill_reports(vec![fill_report.clone()]);

    let raw_fill_topic = MessagingSwitchboard::reconciliation_raw_fill_report_topic();
    let pattern: msgbus::MStr<msgbus::Pattern> = raw_fill_topic.into();
    let (handler, saver) = get_any_saving_handler::<FillReport>(None);
    msgbus::subscribe_any(pattern, handler.clone(), None);

    execution_engine.reconcile_execution_mass_status(&mass_status);

    msgbus::unsubscribe_any(pattern, &handler);

    let captured = saver.get_messages();
    assert_eq!(
        captured.len(),
        1,
        "skipped external-order fill must still publish on the raw topic",
    );
    assert_eq!(captured[0], fill_report);
}

#[rstest]
fn test_reconcile_order_status_report_publishes_raw_topic(mut execution_engine: ExecutionEngine) {
    // Each engine reconcile entry point must publish the raw venue report on
    // its `reconciliation.raw.*` topic before any state mutation, so forensic
    // replay can re-run reconciliation against the captured inputs.
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-RAW-STATUS");
    let venue_order_id = VenueOrderId::from("V-RAW-STATUS");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let submitted = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&submitted);

    let report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(100_000),
        Quantity::from(0),
    );

    let topic = MessagingSwitchboard::reconciliation_raw_order_status_report_topic();
    let pattern: msgbus::MStr<msgbus::Pattern> = topic.into();
    let (handler, saver) = get_any_saving_handler::<OrderStatusReport>(None);
    msgbus::subscribe_any(pattern, handler.clone(), None);

    execution_engine.reconcile_order_status_report(&report);

    msgbus::unsubscribe_any(pattern, &handler);

    let captured = saver.get_messages();
    assert_eq!(
        captured.len(),
        1,
        "raw OrderStatusReport must be published once"
    );
    assert_eq!(captured[0], report);
}

#[rstest]
fn test_reconcile_fill_report_publishes_raw_topic(mut execution_engine: ExecutionEngine) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-RAW-FILL");
    let venue_order_id = VenueOrderId::from("V-RAW-FILL");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let submitted = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&submitted);
    let accepted = TestOrderEventStubs::accepted(&order, AccountId::test_default(), venue_order_id);
    execution_engine.process(&accepted);

    let report = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-RAW-FILL"),
        Quantity::from(50_000),
        Price::from("1.00000"),
    );

    let topic = MessagingSwitchboard::reconciliation_raw_fill_report_topic();
    let pattern: msgbus::MStr<msgbus::Pattern> = topic.into();
    let (handler, saver) = get_any_saving_handler::<FillReport>(None);
    msgbus::subscribe_any(pattern, handler.clone(), None);

    execution_engine.reconcile_fill_report(&report);

    msgbus::unsubscribe_any(pattern, &handler);

    let captured = saver.get_messages();
    assert_eq!(captured.len(), 1, "raw FillReport must be published once");
    assert_eq!(captured[0], report);
}

#[rstest]
fn test_reconcile_order_with_fills_publishes_order_and_each_fill(
    mut execution_engine: ExecutionEngine,
) {
    // Verifies the fan-out: one OrderStatusReport publish plus one FillReport
    // publish per fill in the slice, each on its matching raw topic.
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-RAW-BUNDLE");
    let venue_order_id = VenueOrderId::from("V-RAW-BUNDLE");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    let submitted = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&submitted);
    let accepted = TestOrderEventStubs::accepted(&order, AccountId::test_default(), venue_order_id);
    execution_engine.process(&accepted);

    let order_report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    );
    let fill1 = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-RAW-BUNDLE-1"),
        Quantity::from(30_000),
        Price::from("1.00000"),
    );
    let fill2 = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-RAW-BUNDLE-2"),
        Quantity::from(40_000),
        Price::from("1.00001"),
    );
    let fill3 = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-RAW-BUNDLE-3"),
        Quantity::from(30_000),
        Price::from("1.00002"),
    );

    let order_topic = MessagingSwitchboard::reconciliation_raw_order_status_report_topic();
    let fill_topic = MessagingSwitchboard::reconciliation_raw_fill_report_topic();
    let order_pattern: msgbus::MStr<msgbus::Pattern> = order_topic.into();
    let fill_pattern: msgbus::MStr<msgbus::Pattern> = fill_topic.into();
    let (order_handler, order_saver) = get_any_saving_handler::<OrderStatusReport>(None);
    let (fill_handler, fill_saver) = get_any_saving_handler::<FillReport>(None);
    msgbus::subscribe_any(order_pattern, order_handler.clone(), None);
    msgbus::subscribe_any(fill_pattern, fill_handler.clone(), None);

    execution_engine.reconcile_order_with_fills(
        &order_report,
        &[fill1.clone(), fill2.clone(), fill3.clone()],
    );

    msgbus::unsubscribe_any(order_pattern, &order_handler);
    msgbus::unsubscribe_any(fill_pattern, &fill_handler);

    let orders = order_saver.get_messages();
    assert_eq!(orders.len(), 1, "exactly one OrderStatusReport published");
    assert_eq!(orders[0], order_report);

    let fills = fill_saver.get_messages();
    assert_eq!(fills.len(), 3, "one publish per fill in the input slice");
    assert_eq!(fills[0], fill1);
    assert_eq!(fills[1], fill2);
    assert_eq!(fills[2], fill3);
}

#[rstest]
fn test_reconcile_position_report_publishes_raw_topic(mut execution_engine: ExecutionEngine) {
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let report = create_position_report(
        instrument.id(),
        PositionSide::Long,
        Quantity::from(100_000),
        None,
    );

    let topic = MessagingSwitchboard::reconciliation_raw_position_status_report_topic();
    let pattern: msgbus::MStr<msgbus::Pattern> = topic.into();
    let (handler, saver) = get_any_saving_handler::<PositionStatusReport>(None);
    msgbus::subscribe_any(pattern, handler.clone(), None);

    execution_engine.reconcile_position_report(&report);

    msgbus::unsubscribe_any(pattern, &handler);

    let captured = saver.get_messages();
    assert_eq!(
        captured.len(),
        1,
        "raw PositionStatusReport must be published once"
    );
    assert_eq!(captured[0], report);
}

#[rstest]
fn test_get_all_clients_empty(execution_engine: ExecutionEngine) {
    let clients = execution_engine.get_all_clients();

    assert!(clients.is_empty());
}

#[rstest]
fn test_get_all_clients_with_registered_client(
    mut execution_engine: ExecutionEngine,
    stub_client: StubExecutionClient,
) {
    let client_id = stub_client.client_id();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let clients = execution_engine.get_all_clients();

    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0].client_id(), client_id);
}

#[rstest]
fn test_get_all_clients_includes_default_client(mut execution_engine: ExecutionEngine) {
    let default_client = StubExecutionClient::new(
        ClientId::from("DEFAULT"),
        AccountId::from("DEFAULT-ACCOUNT"),
        Venue::from("DEFAULT"),
        OmsType::Netting,
        None,
    );
    let default_id = default_client.client_id();
    execution_engine.register_default_client(Box::new(default_client));

    let clients = execution_engine.get_all_clients();

    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0].client_id(), default_id);
}

#[rstest]
fn test_get_all_clients_with_registered_and_default(
    mut execution_engine: ExecutionEngine,
    stub_client: StubExecutionClient,
) {
    let registered_id = stub_client.client_id();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    let default_client = StubExecutionClient::new(
        ClientId::from("DEFAULT"),
        AccountId::from("DEFAULT-ACCOUNT"),
        Venue::from("DEFAULT"),
        OmsType::Netting,
        None,
    );
    let default_id = default_client.client_id();
    execution_engine.register_default_client(Box::new(default_client));

    let clients = execution_engine.get_all_clients();
    let client_ids: HashSet<ClientId> = clients.iter().map(|c| c.client_id()).collect();

    assert_eq!(clients.len(), 2);
    assert!(client_ids.contains(&registered_id));
    assert!(client_ids.contains(&default_id));
}

#[rstest]
fn test_query_account_routes_by_account_issuer_client_id(mut execution_engine: ExecutionEngine) {
    let client = StubExecutionClient::new(
        ClientId::from("IBKR"),
        AccountId::from("IBKR-PRIMARY"),
        Venue::from("BROKER"),
        OmsType::Netting,
        None,
    );
    let queried_account_ids = client.queried_account_ids();
    execution_engine.register_client(Box::new(client)).unwrap();

    let account_id = AccountId::from("IBKR-123");
    let query_account = QueryAccount {
        trader_id: TraderId::test_default(),
        client_id: None,
        account_id,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::QueryAccount(query_account));

    assert_eq!(queried_account_ids.borrow().as_slice(), &[account_id]);
}

#[rstest]
fn test_query_account_routes_by_account_issuer_venue(mut execution_engine: ExecutionEngine) {
    let client = StubExecutionClient::new(
        ClientId::from("BROKER"),
        AccountId::from("BROKER-PRIMARY"),
        Venue::from("IBKR"),
        OmsType::Netting,
        None,
    );
    let queried_account_ids = client.queried_account_ids();
    execution_engine.register_client(Box::new(client)).unwrap();
    execution_engine
        .register_venue_routing(ClientId::from("BROKER"), Venue::from("IBKR"))
        .unwrap();

    let account_id = AccountId::from("IBKR-123");
    let query_account = QueryAccount {
        trader_id: TraderId::test_default(),
        client_id: None,
        account_id,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::QueryAccount(query_account));

    assert_eq!(queried_account_ids.borrow().as_slice(), &[account_id]);
}

#[rstest]
fn test_query_account_falls_back_to_default_client(mut execution_engine: ExecutionEngine) {
    let default_client = StubExecutionClient::new(
        ClientId::from("DEFAULT"),
        AccountId::from("DEFAULT-ACCOUNT"),
        Venue::from("DEFAULT"),
        OmsType::Netting,
        None,
    );
    let queried_account_ids = default_client.queried_account_ids();
    execution_engine.register_default_client(Box::new(default_client));

    let account_id = AccountId::from("IBKR-123");
    let query_account = QueryAccount {
        trader_id: TraderId::test_default(),
        client_id: None,
        account_id,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::QueryAccount(query_account));

    assert_eq!(queried_account_ids.borrow().as_slice(), &[account_id]);
}

#[rstest]
fn test_query_account_without_client_does_not_panic_when_unrouted(
    execution_engine: ExecutionEngine,
) {
    let query_account = QueryAccount {
        trader_id: TraderId::test_default(),
        client_id: None,
        account_id: AccountId::from("IBKR-123"),
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::QueryAccount(query_account));

    assert_eq!(execution_engine.command_count(), 1);
}

#[rstest]
#[case::venue_only(None)]
#[case::unknown_client_fallback(Some(ClientId::from("RANDOM_VENUE")))]
fn test_submit_order_routes_by_instrument_venue(
    mut execution_engine: ExecutionEngine,
    #[case] client_id: Option<ClientId>,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let client = StubExecutionClient::new(
        ClientId::from("SIM_CLIENT"),
        AccountId::from("SIM-ACCOUNT"),
        instrument.id.venue,
        OmsType::Netting,
        None,
    );
    let submitted_order_ids = client.submitted_order_ids();
    execution_engine.register_client(Box::new(client)).unwrap();
    execution_engine
        .register_venue_routing(ClientId::from("SIM_CLIENT"), instrument.id.venue)
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(10))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, true)
        .unwrap();

    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        client_id,
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    assert_eq!(
        submitted_order_ids.borrow().as_slice(),
        &[order.client_order_id()],
    );
    assert_eq!(
        execution_engine
            .cache()
            .borrow()
            .client_id(&order.client_order_id())
            .copied(),
        Some(ClientId::from("SIM_CLIENT")),
    );
}

#[rstest]
fn test_submit_order_claims_venue_routed_client_origin(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = futures_contract_xcme();
    let client_id = ClientId::from("ROUTING");
    let client = StubExecutionClient::new(
        client_id,
        AccountId::from("ROUTING-ACCOUNT"),
        Venue::from("BROKER"),
        OmsType::Netting,
        None,
    )
    .with_handles_all_order_venues();
    let submitted_order_ids = client.submitted_order_ids();
    execution_engine.register_client(Box::new(client)).unwrap();
    execution_engine
        .register_venue_routing(client_id, instrument.id.venue)
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-ROUTED-ORIGIN-001"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let cache = execution_engine.cache().borrow();
    assert_eq!(
        cache.client_id(&order.client_order_id()).copied(),
        Some(client_id),
    );
    assert_eq!(
        submitted_order_ids.borrow().as_slice(),
        &[order.client_order_id()],
    );
}

#[rstest]
fn test_submit_order_rejects_conflicting_cached_client_origin(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let existing_client_id = ClientId::from("CLIENT_A");
    let routed_client_id = ClientId::from("CLIENT_B");
    let client = StubExecutionClient::new(
        routed_client_id,
        AccountId::from("CLIENT-B-ACCOUNT"),
        instrument.id.venue,
        OmsType::Netting,
        None,
    );
    let submitted_order_ids = client.submitted_order_ids();
    execution_engine.register_client(Box::new(client)).unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-CONFLICTING-ORIGIN-001"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(10))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(existing_client_id), false)
        .unwrap();

    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(routed_client_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let cache = execution_engine.cache().borrow();
    assert_eq!(
        cache.client_id(&order.client_order_id()).copied(),
        Some(existing_client_id),
    );
    assert_eq!(
        cache.order(&order.client_order_id()).unwrap().status(),
        OrderStatus::Denied
    );
    assert!(submitted_order_ids.borrow().is_empty());
}

#[rstest]
fn test_submit_order_transports_when_origin_persistence_cannot_be_enqueued(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let client_id = ClientId::from("CLIENT-B");
    let client = StubExecutionClient::new(
        client_id,
        AccountId::from("CLIENT-B-ACCOUNT"),
        instrument.id.venue,
        OmsType::Netting,
        None,
    );
    let submitted_order_ids = client.submitted_order_ids();
    execution_engine.register_client(Box::new(client)).unwrap();
    let (database, _control) = FailNthAddOrderDatabase::create();
    execution_engine
        .cache()
        .borrow_mut()
        .set_database(Box::new(database));

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-PERSISTENCE-FAIL-001"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(10))
        .build();

    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(client_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let cache = execution_engine.cache().borrow();
    assert_eq!(cache.client_id(&order.client_order_id()), Some(&client_id));
    assert_eq!(
        cache.order(&order.client_order_id()).unwrap().status(),
        OrderStatus::Initialized
    );
    assert_eq!(
        submitted_order_ids.borrow().as_slice(),
        &[order.client_order_id()]
    );
}

#[rstest]
#[case(false)]
#[case(true)]
fn test_submit_order_list_claims_are_atomic(
    mut execution_engine: ExecutionEngine,
    #[case] has_conflicting_origin: bool,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let existing_client_id = ClientId::from("CLIENT_A");
    let routed_client_id = ClientId::from("CLIENT_B");
    let client = StubExecutionClient::new(
        routed_client_id,
        AccountId::from("CLIENT-B-ACCOUNT"),
        instrument.id.venue,
        OmsType::Netting,
        None,
    );
    let submitted_order_ids = client.submitted_order_ids();
    execution_engine.register_client(Box::new(client)).unwrap();
    execution_engine
        .register_venue_routing(routed_client_id, instrument.id.venue)
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let entry = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-LIST-ORIGIN-001"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let stop_loss = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-LIST-ORIGIN-002"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from("0.50000"))
        .build();
    let orders = [entry.clone(), stop_loss.clone()];

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(entry.clone(), None, None, false)
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            stop_loss.clone(),
            None,
            has_conflicting_origin.then_some(existing_client_id),
            false,
        )
        .unwrap();

    let order_list = OrderList::new(
        OrderListId::from("L-ORIGIN-CLAIM"),
        instrument.id,
        strategy_id,
        orders.iter().map(|order| order.client_order_id()).collect(),
        UnixNanos::default(),
    );
    let submit_order_list = SubmitOrderList {
        trader_id,
        client_id: None,
        strategy_id,
        instrument_id: instrument.id,
        order_list,
        order_inits: orders
            .iter()
            .map(|order| order.init_event().clone())
            .collect(),
        exec_algorithm_id: None,
        position_id: None,
        params: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::SubmitOrderList(submit_order_list));

    let cache = execution_engine.cache().borrow();
    if has_conflicting_origin {
        assert_eq!(cache.client_id(&entry.client_order_id()), None);
        assert_eq!(
            cache.client_id(&stop_loss.client_order_id()).copied(),
            Some(existing_client_id),
        );
        assert!(submitted_order_ids.borrow().is_empty());
    } else {
        for order in &orders {
            assert_eq!(
                cache.client_id(&order.client_order_id()).copied(),
                Some(routed_client_id),
            );
        }
        assert_eq!(
            submitted_order_ids.borrow().as_slice(),
            &[entry.client_order_id(), stop_loss.client_order_id()],
        );
    }
}

#[rstest]
fn test_submit_order_adds_missing_order_to_cache_from_init(mut execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let client_id = ClientId::from("SIM_CLIENT");
    let client = StubExecutionClient::new(
        client_id,
        AccountId::from("SIM-ACCOUNT"),
        instrument.id.venue,
        OmsType::Netting,
        None,
    );
    let submitted_order_ids = client.submitted_order_ids();
    execution_engine.register_client(Box::new(client)).unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(10))
        .build();

    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(client_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let cache = execution_engine.cache().borrow();
    let cached_order = cache
        .order(&order.client_order_id())
        .expect("Order should be cached from the submit command initialization event");

    assert_eq!(cached_order.status(), OrderStatus::Initialized);
    assert_eq!(cached_order.instrument_id(), order.instrument_id());
    assert_eq!(
        cache.client_id(&order.client_order_id()).copied(),
        Some(client_id)
    );
    assert_eq!(
        submitted_order_ids.borrow().as_slice(),
        &[order.client_order_id()],
    );
}

#[rstest]
#[case::in_memory(false)]
#[case::batch_enqueue_rejected(true)]
fn test_submit_order_list_adds_missing_orders_despite_origin_persistence_failure(
    mut execution_engine: ExecutionEngine,
    #[case] reject_batch_enqueue: bool,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let client_id = ClientId::from("SIM_CLIENT");
    let client = StubExecutionClient::new(
        client_id,
        AccountId::from("SIM-ACCOUNT"),
        instrument.id.venue,
        OmsType::Netting,
        None,
    );
    let submitted_order_ids = client.submitted_order_ids();
    execution_engine.register_client(Box::new(client)).unwrap();

    if reject_batch_enqueue {
        let (database, _control) = FailNthAddOrderDatabase::create();
        execution_engine
            .cache()
            .borrow_mut()
            .set_database(Box::new(database));
    }

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let entry = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let stop_loss = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-002-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from_str("0.50000").unwrap())
        .build();

    let orders = [entry.clone(), stop_loss.clone()];
    let order_list = OrderList::new(
        OrderListId::from("1"),
        instrument.id,
        strategy_id,
        orders.iter().map(|o| o.client_order_id()).collect(),
        UnixNanos::default(),
    );

    let submit_order_list = SubmitOrderList {
        trader_id,
        client_id: Some(client_id),
        strategy_id,
        instrument_id: instrument.id,
        order_list,
        order_inits: orders.iter().map(|o| o.init_event().clone()).collect(),
        exec_algorithm_id: None,
        position_id: None,
        params: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::SubmitOrderList(submit_order_list));

    let cache = execution_engine.cache().borrow();
    for order in &orders {
        let cached_order = cache
            .order(&order.client_order_id())
            .expect("Order should be cached from the order list initialization events");

        assert_eq!(cached_order.status(), OrderStatus::Initialized);
        assert_eq!(cached_order.init_event(), order.init_event());
        assert_eq!(cached_order.instrument_id(), order.instrument_id());
        assert_eq!(
            cache.client_id(&order.client_order_id()).copied(),
            Some(client_id)
        );
    }

    assert_eq!(
        submitted_order_ids.borrow().as_slice(),
        &[entry.client_order_id(), stop_loss.client_order_id()],
    );
}

#[rstest]
fn test_submit_order_list_denies_when_client_submit_fails(mut execution_engine: ExecutionEngine) {
    capture_reconciliation_logs();
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let client_id = ClientId::from("SIM_CLIENT");
    let client = StubExecutionClient::new(
        client_id,
        AccountId::from("SIM-ACCOUNT"),
        instrument.id.venue,
        OmsType::Netting,
        None,
    )
    .with_submit_order_list_error("password=SYN-password token=SYN-token");
    let submitted_order_ids = client.submitted_order_ids();
    execution_engine.register_client(Box::new(client)).unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let entry = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-SUBMIT-LIST-FAIL-001"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let stop_loss = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-SUBMIT-LIST-FAIL-002"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from_str("0.50000").unwrap())
        .build();

    let orders = [entry, stop_loss];
    for order in &orders {
        execution_engine
            .cache()
            .borrow_mut()
            .add_order(order.clone(), None, Some(client_id), true)
            .unwrap();
    }

    let order_list = OrderList::new(
        OrderListId::from("L-SUBMIT-FAIL"),
        instrument.id,
        strategy_id,
        orders.iter().map(|order| order.client_order_id()).collect(),
        UnixNanos::default(),
    );

    let submit_order_list = SubmitOrderList {
        trader_id,
        client_id: Some(client_id),
        strategy_id,
        instrument_id: instrument.id,
        order_list,
        order_inits: orders
            .iter()
            .map(|order| order.init_event().clone())
            .collect(),
        exec_algorithm_id: None,
        position_id: None,
        params: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };

    take_reconciliation_logs();
    execution_engine.execute(TradingCommand::SubmitOrderList(submit_order_list));

    assert_eq!(
        take_reconciliation_logs(),
        vec![(
            Level::Error,
            "Error submitting order list to client SIM_CLIENT".to_string()
        )]
    );
    let cache = execution_engine.cache().borrow();
    for order in &orders {
        let cached_order = cache
            .order(&order.client_order_id())
            .expect("Order should be retrievable from cache");
        assert_eq!(cached_order.status(), OrderStatus::Denied);

        if let OrderEventAny::Denied(denied) = cached_order.last_event() {
            assert_eq!(
                denied.reason,
                "SUBMIT_FAILED: password=SYN-password token=SYN-token"
            );
        } else {
            panic!("Expected OrderDenied event");
        }
    }
    assert!(submitted_order_ids.borrow().is_empty());
}

#[rstest]
fn test_submit_order_list_denies_cached_orders_when_missing_order_has_no_init(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let client_id = ClientId::from("SIM_CLIENT");
    let client = StubExecutionClient::new(
        client_id,
        AccountId::from("SIM-ACCOUNT"),
        instrument.id.venue,
        OmsType::Netting,
        None,
    );
    let submitted_order_ids = client.submitted_order_ids();
    execution_engine.register_client(Box::new(client)).unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let entry = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let stop_loss = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-002-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from_str("0.50000").unwrap())
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(entry.clone(), None, Some(client_id), true)
        .unwrap();

    let order_list = OrderList::new(
        OrderListId::from("1"),
        instrument.id,
        strategy_id,
        vec![entry.client_order_id(), stop_loss.client_order_id()],
        UnixNanos::default(),
    );

    let submit_order_list = SubmitOrderList {
        trader_id,
        client_id: Some(client_id),
        strategy_id,
        instrument_id: instrument.id,
        order_list,
        order_inits: vec![entry.init_event().clone()],
        exec_algorithm_id: None,
        position_id: None,
        params: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };

    execution_engine.execute(TradingCommand::SubmitOrderList(submit_order_list));

    let cache = execution_engine.cache().borrow();
    let cached_entry = cache
        .order(&entry.client_order_id())
        .expect("Cached order should remain available for denial");

    assert_eq!(cached_entry.status(), OrderStatus::Denied);
    if let OrderEventAny::Denied(denied) = cached_entry.last_event() {
        assert_eq!(denied.reason, "ORDER_LIST_INCOMPLETE: 1",);
    } else {
        panic!("Expected OrderDenied event");
    }
    assert!(!cache.order_exists(&stop_loss.client_order_id()));
    assert!(submitted_order_ids.borrow().is_empty());
}

#[rstest]
fn test_modify_order_routes_by_account_issuer_before_instrument_venue(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let account_client = StubExecutionClient::new(
        ClientId::from("ACCOUNT"),
        AccountId::from("ACCOUNT-PRIMARY"),
        Venue::from("ACCOUNT"),
        OmsType::Netting,
        None,
    )
    .with_handles_all_order_venues();
    let account_modified_order_ids = account_client.modified_order_ids();
    execution_engine
        .register_client(Box::new(account_client))
        .unwrap();

    let venue_client = StubExecutionClient::new(
        ClientId::from("SIM_CLIENT"),
        AccountId::from("SIM-ACCOUNT"),
        instrument.id.venue,
        OmsType::Netting,
        None,
    );
    let venue_modified_order_ids = venue_client.modified_order_ids();
    execution_engine
        .register_client(Box::new(venue_client))
        .unwrap();
    execution_engine
        .register_venue_routing(ClientId::from("SIM_CLIENT"), instrument.id.venue)
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(10))
        .submit(true)
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, true)
        .unwrap();

    let modify_order = ModifyOrder::new(
        trader_id,
        None,
        strategy_id,
        instrument.id,
        order.client_order_id(),
        None,
        Some(Quantity::from(20)),
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    );

    execution_engine.execute(TradingCommand::ModifyOrder(modify_order));

    assert_eq!(
        account_modified_order_ids.borrow().as_slice(),
        &[order.client_order_id()],
    );
    assert!(venue_modified_order_ids.borrow().is_empty());
}

#[rstest]
fn test_submit_order_with_no_client_denies_order(execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(10))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, None, true)
        .unwrap();

    let submit_order = SubmitOrder::from_order(
        &order,
        trader_id,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    // No clients registered, no default client: should deny the order
    execution_engine.execute(TradingCommand::SubmitOrder(submit_order));

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(cached_order.status(), OrderStatus::Denied);
    if let OrderEventAny::Denied(denied) = cached_order.last_event() {
        assert_eq!(
            denied.reason,
            "NO_EXECUTION_CLIENT: client_id=NONE, venue=SIM",
        );
    } else {
        panic!("Expected OrderDenied event");
    }
}

#[rstest]
fn test_cancel_denial_releases_only_matching_pending_suppression(
    mut execution_engine: ExecutionEngine,
    #[values(false, true)] reverse: bool,
) {
    let (_, order) =
        prepare_accepted_order_with_account(&mut execution_engine, CashAccount::default().into());
    let causes = [UUID4::new(), UUID4::new()];
    for cause in causes {
        let mut event = OrderPendingCancelSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .venue_order_id(order.venue_order_id().unwrap())
            .account_id(order.account_id().unwrap())
            .build();
        event.causation_id = Some(cause);
        execution_engine.process(&OrderEventAny::PendingCancel(event));
    }

    execution_engine
        .cache()
        .borrow_mut()
        .update_order_pending_cancel_local(&order);

    let causes = if reverse {
        [causes[1], causes[0]]
    } else {
        causes
    };

    for (index, cause) in [None, Some(UUID4::new()), Some(causes[0]), Some(causes[1])]
        .into_iter()
        .enumerate()
    {
        let event = OrderCancelDeniedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .venue_order_id(order.venue_order_id().unwrap())
            .account_id(order.account_id().unwrap())
            .maybe_causation_id(cause)
            .build();
        execution_engine.process(&OrderEventAny::CancelDenied(event));
        let cache = execution_engine.cache().borrow();
        let cached = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(
            cache.is_order_pending_cancel_local(&order.client_order_id()),
            index < 3
        );
        assert_eq!(
            cached.status(),
            if index < 3 {
                OrderStatus::PendingCancel
            } else {
                OrderStatus::Accepted
            }
        );
        assert_eq!(cached.quantity(), order.quantity());
        assert_eq!(cached.filled_qty(), order.filled_qty());
    }
}

#[rstest]
fn test_command_with_no_client_denies_without_synthetic_pending(
    execution_engine: ExecutionEngine,
    #[values(false, true)] known: bool,
    #[values(false, true)] modify: bool,
    #[values(false, true)] batch: bool,
) {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim().id())
        .quantity(Quantity::from(300_000))
        .price(Price::from("1.23456"))
        .build();
    let accepted = TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    );
    order.apply(accepted).unwrap();

    if known {
        execution_engine
            .cache()
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let cause = UUID4::new();

    let command = if modify {
        let command = ModifyOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.venue_order_id(),
            Some(Quantity::from(200_000)),
            None,
            None,
            cause,
            19.into(),
            None,
            None,
            None,
        );

        if batch {
            TradingCommand::ModifyOrders(BatchModifyOrders::new(
                order.trader_id(),
                None,
                order.strategy_id(),
                order.instrument_id(),
                vec![command],
                UUID4::new(),
                23.into(),
                None,
                None,
                None,
            ))
        } else {
            TradingCommand::ModifyOrder(command)
        }
    } else {
        let command = CancelOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.venue_order_id(),
            cause,
            19.into(),
            None,
            None,
            None,
        );

        if batch {
            TradingCommand::CancelOrders(BatchCancelOrders::new(
                order.trader_id(),
                None,
                order.strategy_id(),
                order.instrument_id(),
                vec![command],
                UUID4::new(),
                23.into(),
                None,
                None,
                None,
            ))
        } else {
            TradingCommand::CancelOrder(command)
        }
    };

    let received = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));

    let handler = TypedHandler::from({
        let received = received.clone();
        move |event: &OrderEventAny| received.borrow_mut().push(event.clone())
    });

    let topic = switchboard::get_event_order_topic(order.strategy_id());
    msgbus::subscribe_order_events(topic.into(), handler.clone(), None);
    execution_engine.execute(command);
    msgbus::unsubscribe_order_events(topic.into(), &handler);
    let events = received.borrow();
    assert_eq!(events.len(), 1);
    let event = &events[0];
    match event {
        OrderEventAny::ModifyDenied(event) if modify => assert_eq!(event.causation_id, Some(cause)),
        OrderEventAny::CancelDenied(event) if !modify => {
            assert_eq!(event.causation_id, Some(cause));
        }
        other => panic!("expected local command denial, was {other:?}"),
    }

    assert_eq!(event.trader_id(), order.trader_id());
    assert_eq!(event.strategy_id(), order.strategy_id());
    assert_eq!(event.instrument_id(), order.instrument_id());
    assert_eq!(event.client_order_id(), order.client_order_id());
    assert_eq!(event.venue_order_id(), order.venue_order_id());
    assert_eq!(
        event.account_id(),
        if known { order.account_id() } else { None }
    );
    let cache = execution_engine.cache().borrow();
    assert_eq!(cache.order_exists(&order.client_order_id()), known);

    if known {
        let cached = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(cached.status(), OrderStatus::Accepted);
        assert_eq!(cached.quantity(), order.quantity());
        assert_eq!(cached.price(), order.price());
        assert_eq!(cached.filled_qty(), order.filled_qty());
        assert_eq!(cached.event_count(), order.event_count() + 1);
        assert!(!cache.is_order_pending_cancel_local(&order.client_order_id()));
    }
}

#[rstest]
fn test_register_clients_share_venue_without_replacing_route(
    mut execution_engine: ExecutionEngine,
) {
    let client_a = StubExecutionClient::new(
        ClientId::from("CLIENT_A"),
        AccountId::from("ACCOUNT-A"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    let client_b = StubExecutionClient::new(
        ClientId::from("CLIENT_B"),
        AccountId::from("ACCOUNT-B"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );

    execution_engine
        .register_client(Box::new(client_a))
        .unwrap();

    execution_engine
        .register_venue_routing(ClientId::from("CLIENT_A"), Venue::test_default())
        .unwrap();
    execution_engine
        .register_client(Box::new(client_b))
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim().id())
        .quantity(Quantity::from(1))
        .build();
    let clients = execution_engine.get_clients_for_orders(std::slice::from_ref(&order));
    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0].client_id(), ClientId::from("CLIENT_A"));
    assert_eq!(
        execution_engine
            .register_venue_routing(ClientId::from("CLIENT_B"), Venue::test_default())
            .unwrap_err()
            .to_string(),
        "Venue SIM already routed to CLIENT_A, cannot re-route to CLIENT_B",
    );
    let clients = execution_engine.get_clients_for_orders(&[order]);
    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0].client_id(), ClientId::from("CLIENT_A"));
}

#[rstest]
fn test_submit_order_list_with_no_client_denies_all_orders(execution_engine: ExecutionEngine) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let entry = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let stop_loss = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-002-1"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from_str("0.50000").unwrap())
        .build();

    let orders = [entry.clone(), stop_loss.clone()];

    for order in &orders {
        execution_engine
            .cache()
            .borrow_mut()
            .add_order(order.clone(), None, None, true)
            .unwrap();
    }

    let order_list = OrderList::new(
        OrderListId::from("1"),
        instrument.id,
        strategy_id,
        vec![entry.client_order_id(), stop_loss.client_order_id()],
        UnixNanos::default(),
    );

    let submit_order_list = SubmitOrderList {
        trader_id,
        client_id: None,
        strategy_id,
        instrument_id: instrument.id,
        order_list,
        order_inits: orders.iter().map(|o| o.init_event().clone()).collect(),
        exec_algorithm_id: None,
        position_id: None,
        params: None,
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        correlation_id: None,
        causation_id: None,
    };

    // No clients registered: all child orders should be denied
    execution_engine.execute(TradingCommand::SubmitOrderList(submit_order_list));

    let cache = execution_engine.cache().borrow();
    let cached_entry = cache.order(&entry.client_order_id()).unwrap();
    let cached_stop = cache.order(&stop_loss.client_order_id()).unwrap();
    assert_eq!(cached_entry.status(), OrderStatus::Denied);
    assert_eq!(cached_stop.status(), OrderStatus::Denied);
    for cached in [cached_entry, cached_stop] {
        if let OrderEventAny::Denied(denied) = cached.last_event() {
            assert_eq!(
                denied.reason,
                "NO_EXECUTION_CLIENT: client_id=NONE, venue=SIM",
            );
        } else {
            panic!("Expected OrderDenied event");
        }
    }
}

#[rstest]
fn test_start_purge_timers_registers_when_configured() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        purge_closed_orders_interval_mins: Some(5),
        purge_closed_positions_interval_mins: Some(10),
        purge_account_events_interval_mins: Some(15),
        ..Default::default()
    };

    let mut engine = ExecutionEngine::new(clock.clone(), cache, Some(config));
    engine.start();

    let names = clock
        .borrow()
        .timer_names()
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
    assert!(
        names
            .iter()
            .any(|i: &String| i == "ExecEngine_PURGE_CLOSED_ORDERS")
    );
    assert!(
        names
            .iter()
            .any(|i: &String| i == "ExecEngine_PURGE_CLOSED_POSITIONS")
    );
    assert!(
        names
            .iter()
            .any(|i: &String| i == "ExecEngine_PURGE_ACCOUNT_EVENTS")
    );
    assert_eq!(clock.borrow().timer_count(), 3);
}

#[rstest]
fn test_start_purge_timers_not_registered_when_unconfigured() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = ExecutionEngine::new(clock.clone(), cache, None);
    engine.start();

    assert_eq!(clock.borrow().timer_count(), 0);
}

#[rstest]
fn test_start_purge_timers_zero_interval_skipped() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        purge_closed_orders_interval_mins: Some(0),
        purge_closed_positions_interval_mins: Some(0),
        purge_account_events_interval_mins: Some(0),
        ..Default::default()
    };

    let mut engine = ExecutionEngine::new(clock.clone(), cache, Some(config));
    engine.start();

    assert_eq!(clock.borrow().timer_count(), 0);
}

#[rstest]
fn test_start_purge_timers_overflowing_interval_skipped() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        purge_closed_orders_interval_mins: Some(u32::MAX),
        purge_closed_positions_interval_mins: Some(10),
        purge_account_events_interval_mins: Some(15),
        ..Default::default()
    };

    let mut engine = ExecutionEngine::new(clock.clone(), cache, Some(config));
    engine.start();

    let names = clock
        .borrow()
        .timer_names()
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
    assert!(
        !names
            .iter()
            .any(|i: &String| i == "ExecEngine_PURGE_CLOSED_ORDERS")
    );
    assert!(
        names
            .iter()
            .any(|i: &String| i == "ExecEngine_PURGE_CLOSED_POSITIONS")
    );
    assert!(
        names
            .iter()
            .any(|i: &String| i == "ExecEngine_PURGE_ACCOUNT_EVENTS")
    );
    assert_eq!(clock.borrow().timer_count(), 2);
}

#[rstest]
fn test_start_purge_timers_first_event_time_overflow_skipped() {
    let test_clock = VirtualClock::new();
    test_clock.set_time(UnixNanos::from(1_000_000_000_000_u64));
    let clock = Rc::new(RefCell::new(test_clock));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        purge_closed_orders_interval_mins: Some(5),
        purge_closed_positions_interval_mins: Some(307_445_734),
        purge_account_events_interval_mins: Some(15),
        ..Default::default()
    };

    let mut engine = ExecutionEngine::new(clock.clone(), cache, Some(config));
    engine.start();

    let names = clock
        .borrow()
        .timer_names()
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
    assert!(
        names
            .iter()
            .any(|i: &String| i == "ExecEngine_PURGE_CLOSED_ORDERS")
    );
    assert!(
        !names
            .iter()
            .any(|i: &String| i == "ExecEngine_PURGE_CLOSED_POSITIONS")
    );
    assert!(
        names
            .iter()
            .any(|i: &String| i == "ExecEngine_PURGE_ACCOUNT_EVENTS")
    );
    assert_eq!(clock.borrow().timer_count(), 2);
}

#[rstest]
fn test_stop_purge_timers_cancels_timers() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        purge_closed_orders_interval_mins: Some(5),
        purge_closed_positions_interval_mins: Some(10),
        purge_account_events_interval_mins: Some(15),
        ..Default::default()
    };

    let mut engine = ExecutionEngine::new(clock.clone(), cache, Some(config));
    engine.start();
    assert_eq!(clock.borrow().timer_count(), 3);

    engine.stop();
    assert_eq!(clock.borrow().timer_count(), 0);
}

#[rstest]
fn test_purge_closed_orders_timer_fires_callback(#[values(false, true)] purge_from_database: bool) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    let account_id = AccountId::new("SIM-001");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    order = cache.borrow_mut().update_order(&submitted).unwrap();

    let accepted = TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::new("V-001"));
    order = cache.borrow_mut().update_order(&accepted).unwrap();

    let filled = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-1")),
        None,
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    order = cache.borrow_mut().update_order(&filled).unwrap();

    assert!(order.is_closed());

    let OrderEventAny::Filled(mut open_fill) = filled else {
        panic!("expected an opening fill");
    };

    let position_id = PositionId::from("P-TIMER-PURGE");
    open_fill.position_id = Some(position_id);
    let mut position = Position::new(&instrument, open_fill.clone());
    let mut close_fill = open_fill;
    close_fill.event_id = UUID4::new();
    close_fill.trade_id = TradeId::from("T-TIMER-CLOSE");
    close_fill.order_side = OrderSide::Sell;
    close_fill.ts_event = UnixNanos::from(2);
    close_fill.ts_init = UnixNanos::from(3);
    position.try_apply(&close_fill).unwrap();
    cache
        .borrow_mut()
        .add_position_without_order(&position, OmsType::Netting)
        .unwrap();
    let first = AccountAny::from(CashAccount::default())
        .last_event()
        .unwrap();
    let mut second = first.clone();
    second.event_id = UUID4::new();
    second.ts_event = UnixNanos::from(4);
    second.ts_init = UnixNanos::from(5);
    cache
        .borrow_mut()
        .add_account(AccountAny::from_events(&[first.clone(), second]).unwrap())
        .unwrap();
    let (database, control) = FailNthAddOrderDatabase::create();
    cache.borrow_mut().set_database(Box::new(database));

    let config = ExecutionEngineConfig {
        purge_closed_orders_interval_mins: Some(1),
        purge_closed_orders_buffer_mins: Some(0),
        purge_closed_positions_interval_mins: Some(1),
        purge_closed_positions_buffer_mins: Some(0),
        purge_account_events_interval_mins: Some(1),
        purge_account_events_lookback_mins: Some(0),
        purge_from_database,
        ..Default::default()
    };

    let mut engine = ExecutionEngine::new(clock.clone(), cache.clone(), Some(config));
    engine.start();

    assert_eq!(
        cache
            .borrow()
            .orders_closed(None, None, None, None, None)
            .len(),
        1
    );

    let interval_ns = NANOSECONDS_IN_MINUTE;
    let events = clock
        .borrow_mut()
        .advance_time(UnixNanos::from(interval_ns + 1), true);
    let handlers = clock.borrow().match_handlers(events);
    for handler in handlers {
        handler.callback.call(handler.event);
    }

    assert_eq!(
        cache
            .borrow()
            .orders_closed(None, None, None, None, None)
            .len(),
        0
    );
    assert!(!cache.borrow().position_exists(&position_id));
    assert_eq!(
        cache
            .borrow()
            .account(&first.account_id)
            .unwrap()
            .events()
            .len(),
        1
    );
    assert_eq!(
        control.deleted_orders(),
        if purge_from_database {
            vec![order.client_order_id()]
        } else {
            vec![]
        }
    );
    assert_eq!(
        control.deleted_positions(),
        if purge_from_database {
            vec![position_id]
        } else {
            vec![]
        }
    );
    assert_eq!(
        control.deleted_account_events(),
        if purge_from_database {
            vec![(first.account_id, first.event_id.to_string())]
        } else {
            vec![]
        }
    );
}

#[rstest]
fn test_start_snapshot_timer_registers_when_configured() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        snapshot_positions_interval_secs: Some(1.0),
        ..Default::default()
    };

    let mut engine = ExecutionEngine::new(clock.clone(), cache, Some(config));
    engine.start();

    assert!(
        clock
            .borrow()
            .timer_names()
            .contains(&"ExecEngine_SNAPSHOT_POSITIONS")
    );
    assert_eq!(clock.borrow().timer_count(), 1);
}

#[rstest]
fn test_start_snapshot_timer_zero_interval_skipped() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        snapshot_positions_interval_secs: Some(0.0),
        ..Default::default()
    };

    let mut engine = ExecutionEngine::new(clock.clone(), cache, Some(config));
    engine.start();

    assert_eq!(clock.borrow().timer_count(), 0);
}

#[rstest]
#[case::stop("stop")]
#[case::reset("reset")]
#[case::dispose("dispose")]
fn test_snapshot_timer_canceled_on_lifecycle_transition(#[case] action: &str) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        snapshot_positions_interval_secs: Some(1.0),
        ..Default::default()
    };

    let mut engine = ExecutionEngine::new(clock.clone(), cache, Some(config));
    engine.start();
    assert_eq!(clock.borrow().timer_count(), 1);

    match action {
        "stop" => engine.stop(),
        "reset" => engine.reset(),
        "dispose" => engine.dispose(),
        _ => unreachable!(),
    }

    assert_eq!(clock.borrow().timer_count(), 0);
}

#[rstest]
fn test_snapshot_open_position_states_publishes_position_state_snapshot() {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let position = stub_position_long(audusd_sim());
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    // Wide spread so a long marking to ask instead of bid changes the rounded PnL
    let quote = QuoteTick {
        instrument_id: position.instrument_id,
        bid_price: Price::from("2.00020"),
        ask_price: Price::from("3.00020"),
        bid_size: Quantity::from(1_000_000),
        ask_size: Quantity::from(1_000_000),
        ts_event: UnixNanos::default(),
        ts_init: UnixNanos::default(),
    };
    cache.borrow_mut().add_quote(quote).unwrap();
    assert!(!cache.borrow().has_backing());

    let ts_snapshot = UnixNanos::from(123_456_789);
    clock.borrow_mut().advance_time(ts_snapshot, true);

    let engine = ExecutionEngine::new(clock, cache, None);

    let topic = switchboard::get_snapshot_position_topic(position.id);
    let pattern: msgbus::MStr<msgbus::Pattern> = topic.as_ref().into();
    let (handler, saver) = get_any_saving_handler::<PositionStateSnapshot>(None);
    msgbus::subscribe_any(pattern, handler.clone(), None);

    engine.snapshot_open_position_states();

    msgbus::unsubscribe_any(pattern, &handler);

    let snapshots = saver.get_messages();
    assert_eq!(snapshots.len(), 1);
    let snapshot = &snapshots[0];
    let unrealized_pnl = snapshot
        .unrealized_pnl
        .expect("unrealized PnL should be present when a quote is cached");

    assert_eq!(snapshot.position.id, position.id);
    assert_eq!(snapshot.ts_snapshot, ts_snapshot);
    assert_eq!(unrealized_pnl.currency, Currency::USD());
    assert_eq!(unrealized_pnl.as_decimal(), dec!(1.00));
}

#[rstest]
fn test_snapshot_open_position_states_publishes_snapshot_without_quote() {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let position = stub_position_long(audusd_sim());
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    let ts_snapshot = UnixNanos::from(987_654_321);
    clock.borrow_mut().advance_time(ts_snapshot, true);

    let engine = ExecutionEngine::new(clock, cache, None);

    let topic = switchboard::get_snapshot_position_topic(position.id);
    let pattern: msgbus::MStr<msgbus::Pattern> = topic.as_ref().into();
    let (handler, saver) = get_any_saving_handler::<PositionStateSnapshot>(None);
    msgbus::subscribe_any(pattern, handler.clone(), None);

    engine.snapshot_open_position_states();

    msgbus::unsubscribe_any(pattern, &handler);

    let snapshots = saver.get_messages();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].position.id, position.id);
    assert_eq!(snapshots[0].ts_snapshot, ts_snapshot);
    assert!(snapshots[0].unrealized_pnl.is_none());
}

#[rstest]
fn test_order_lifecycle_snapshots_persist() {
    let (mut engine, control) = order_snapshot_engine();
    let (instrument, order) = prepare_accepted_order(&mut engine);
    let fill = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        VenueOrderId::from("V-001"),
        AccountId::test_default(),
        TradeId::from("T-SNAPSHOT-ORDER"),
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::from("1.0"),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        None,
    ));

    engine.process(&fill);

    let snapshots = control.order_snapshots();
    assert_eq!(snapshots.len(), 3);
    assert_eq!(
        snapshots
            .iter()
            .map(|snapshot| (snapshot.status, snapshot.filled_qty))
            .collect::<Vec<_>>(),
        [
            (OrderStatus::Submitted, Quantity::from(0)),
            (OrderStatus::Accepted, Quantity::from(0)),
            (OrderStatus::Filled, Quantity::from(100_000)),
        ],
    );
    assert!(
        snapshots
            .iter()
            .all(|snapshot| snapshot.client_order_id == order.client_order_id())
    );
}

#[rstest]
fn test_order_submit_denial_snapshots_persist() {
    let (mut engine, control) = order_snapshot_engine();
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let client_id = ClientId::from("IB");
    let instrument = futures_contract_xcme();
    let client = StubExecutionClient::new(
        client_id,
        AccountId::from("IB-001"),
        Venue::from("IB"),
        OmsType::Netting,
        None,
    );
    engine.register_client(Box::new(client)).unwrap();
    engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .quantity(Quantity::from(1))
        .build();
    let command = SubmitOrder::from_order(
        &order,
        trader_id,
        Some(client_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
    );

    engine.execute(TradingCommand::SubmitOrder(command));

    let snapshots = control.order_snapshots();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(
        snapshots
            .iter()
            .map(|snapshot| (snapshot.status, snapshot.filled_qty))
            .collect::<Vec<_>>(),
        [
            (OrderStatus::Initialized, Quantity::from(0)),
            (OrderStatus::Denied, Quantity::from(0)),
        ],
    );
    assert!(
        snapshots
            .iter()
            .all(|snapshot| snapshot.client_order_id == order.client_order_id())
    );
}

fn order_snapshot_engine() -> (ExecutionEngine, FailNthAddOrderDatabaseControl) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let (database, control) = FailNthAddOrderDatabase::create();
    cache.borrow_mut().set_database(Box::new(database));
    let config = ExecutionEngineConfig {
        snapshot_orders: true,
        ..Default::default()
    };
    let engine = ExecutionEngine::new(clock, cache, Some(config));
    (engine, control)
}

#[rstest]
fn test_snapshot_timer_publishes_and_persists_all_open_positions() {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let (database, control) = FailNthAddOrderDatabase::create();
    cache.borrow_mut().set_database(Box::new(database));

    let position = stub_position_long(audusd_sim());
    let instrument_other = InstrumentAny::from(gbpusd_sim());
    let order_other = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_other.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .build();
    let fill_other = OrderFilledTestBuilder::new(&order_other, &instrument_other)
        .position_id(PositionId::from("P-SNAPSHOT-OTHER"))
        .last_px(Price::from("1.0002"))
        .build();
    let position_other = Position::new(&instrument_other, fill_other.into());
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    cache
        .borrow_mut()
        .add_position(&position_other, OmsType::Netting)
        .unwrap();

    let quote = QuoteTick {
        instrument_id: position.instrument_id,
        bid_price: Price::from("2.00020"),
        ask_price: Price::from("2.00030"),
        bid_size: Quantity::from(1_000_000),
        ask_size: Quantity::from(1_000_000),
        ts_event: UnixNanos::default(),
        ts_init: UnixNanos::default(),
    };
    cache.borrow_mut().add_quote(quote).unwrap();

    let config = ExecutionEngineConfig {
        snapshot_positions_interval_secs: Some(1.0),
        ..Default::default()
    };
    let mut engine = ExecutionEngine::new(clock.clone(), cache, Some(config));
    engine.start();

    let topic = switchboard::get_snapshot_position_topic(position.id);
    let pattern: msgbus::MStr<msgbus::Pattern> = topic.as_ref().into();
    let topic_other = switchboard::get_snapshot_position_topic(position_other.id);
    let pattern_other: msgbus::MStr<msgbus::Pattern> = topic_other.as_ref().into();
    let (handler, saver) = get_any_saving_handler::<PositionStateSnapshot>(None);

    msgbus::subscribe_any(pattern, handler.clone(), None);
    msgbus::subscribe_any(pattern_other, handler.clone(), None);

    let events = clock
        .borrow_mut()
        .advance_time(UnixNanos::from(NANOSECONDS_IN_SECOND + 1), true);
    let handlers = clock.borrow().match_handlers(events);
    for handler in handlers {
        handler.callback.call(handler.event);
    }

    msgbus::unsubscribe_any(pattern, &handler);
    msgbus::unsubscribe_any(pattern_other, &handler);

    let snapshots = saver.get_messages();
    assert_eq!(
        snapshots
            .iter()
            .map(|snapshot| snapshot.position.id)
            .collect::<HashSet<_>>(),
        HashSet::from([position.id, position_other.id]),
    );
    assert_eq!(
        control
            .position_snapshots()
            .iter()
            .map(|snapshot| snapshot.position_id)
            .collect::<HashSet<_>>(),
        HashSet::from([position.id, position_other.id]),
    );
}

#[rstest]
fn test_position_lifecycle_snapshots_publish_and_persist() {
    *msgbus::get_message_bus().borrow_mut() = MessageBus::default();

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let (database, control) = FailNthAddOrderDatabase::create();
    cache.borrow_mut().set_database(Box::new(database));
    let config = ExecutionEngineConfig {
        snapshot_positions: true,
        ..Default::default()
    };
    let mut engine = ExecutionEngine::new(clock, cache, Some(config));
    let instrument = audusd_sim();
    let position_id = PositionId::new(format!("{}-{}", instrument.id, StrategyId::test_default()));
    setup_netting_snapshot_engine(&mut engine, &instrument);

    let topic = switchboard::get_snapshot_position_topic(position_id);
    let pattern: msgbus::MStr<msgbus::Pattern> = topic.as_ref().into();
    let (handler, saver) = get_any_saving_handler::<PositionStateSnapshot>(None);
    msgbus::subscribe_any(pattern, handler.clone(), None);

    for (order_id, venue_order_id, trade_id, side, quantity) in [
        (
            "O-SNAPSHOT-OPEN",
            "V-SNAPSHOT-OPEN",
            "T-SNAPSHOT-OPEN",
            OrderSide::Buy,
            100_000,
        ),
        (
            "O-SNAPSHOT-CHANGE",
            "V-SNAPSHOT-CHANGE",
            "T-SNAPSHOT-CHANGE",
            OrderSide::Buy,
            50_000,
        ),
        (
            "O-SNAPSHOT-CLOSE",
            "V-SNAPSHOT-CLOSE",
            "T-SNAPSHOT-CLOSE",
            OrderSide::Sell,
            150_000,
        ),
    ] {
        process_filled_order(
            &mut engine,
            TraderId::test_default(),
            StrategyId::test_default(),
            &instrument,
            order_id,
            venue_order_id,
            trade_id,
            side,
            quantity,
            position_id,
        );
    }

    msgbus::unsubscribe_any(pattern, &handler);

    let published = saver.get_messages();
    let persisted = control.position_snapshots();
    let expected_states = [
        (PositionSide::Long, Quantity::from(100_000)),
        (PositionSide::Long, Quantity::from(150_000)),
        (PositionSide::Flat, Quantity::from(0)),
    ];
    assert_eq!(published.len(), 3);
    assert_eq!(persisted.len(), 3);
    assert_eq!(
        published
            .iter()
            .map(|snapshot| (snapshot.position.side, snapshot.position.quantity))
            .collect::<Vec<_>>(),
        expected_states,
    );
    assert_eq!(
        persisted
            .iter()
            .map(|snapshot| (snapshot.side, snapshot.quantity))
            .collect::<Vec<_>>(),
        expected_states,
    );
}

#[rstest]
fn test_reconcile_order_status_report_creates_external_order_when_filled(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let report = create_order_status_report(
        Some(ClientOrderId::from("autoclose-001")),
        VenueOrderId::from("V-EXT-001"),
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    );

    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let order = cache
        .order(&ClientOrderId::from("autoclose-001"))
        .expect("external order should be in cache");
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.strategy_id(), StrategyId::from("EXTERNAL"));
}

#[rstest]
#[case::filter_enabled(true, false, 1)]
#[case::filter_disabled(false, true, 0)]
fn test_reconcile_execution_report_filters_unclaimed_external_order(
    #[case] filter_unclaimed_external_orders: bool,
    #[case] expected_order_exists: bool,
    #[case] expected_filtered_count: u64,
) {
    let mut execution_engine =
        execution_engine_with_unclaimed_external_order_filter(filter_unclaimed_external_orders);
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-UNCLAIMED-001");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let report = create_order_status_report(
        Some(client_order_id),
        VenueOrderId::from("V-UNCLAIMED-001"),
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(50_000),
        Quantity::from(0),
    );

    execution_engine.reconcile_execution_report(&ExecutionReport::Order(Box::new(report)));

    let order_exists = execution_engine
        .cache()
        .borrow()
        .order_exists(&client_order_id);
    assert_eq!(order_exists, expected_order_exists);
    assert_eq!(
        execution_engine.filtered_unclaimed_external_order_count(),
        expected_filtered_count,
    );

    if filter_unclaimed_external_orders {
        assert_eq!(execution_engine.event_count(), 0);
    } else {
        assert_eq!(execution_engine.event_count(), 1);
    }
}

#[rstest]
fn test_reconcile_execution_mass_status_filters_unclaimed_external_order() {
    let mut execution_engine = execution_engine_with_unclaimed_external_order_filter(true);
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-UNCLAIMED-MASS");
    let venue_order_id = VenueOrderId::from("V-UNCLAIMED-MASS");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order_report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(50_000),
        Quantity::from(0),
    );
    let fill_report = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-UNCLAIMED-MASS"),
        Quantity::from(50_000),
        Price::from("1.00000"),
    );

    let mut mass_status = ExecutionMassStatus::new(
        ClientId::from("SIM"),
        AccountId::test_default(),
        Venue::from("SIM"),
        UnixNanos::from(1_000_000),
        None,
    );
    mass_status.add_order_reports(vec![order_report.clone()]);
    mass_status.add_fill_reports(vec![fill_report.clone()]);

    let raw_order_topic = MessagingSwitchboard::reconciliation_raw_order_status_report_topic();
    let raw_order_pattern: msgbus::MStr<msgbus::Pattern> = raw_order_topic.into();
    let (raw_order_handler, raw_order_saver) = get_any_saving_handler::<OrderStatusReport>(None);
    msgbus::subscribe_any(raw_order_pattern, raw_order_handler.clone(), None);

    let raw_fill_topic = MessagingSwitchboard::reconciliation_raw_fill_report_topic();
    let raw_fill_pattern: msgbus::MStr<msgbus::Pattern> = raw_fill_topic.into();
    let (raw_fill_handler, raw_fill_saver) = get_any_saving_handler::<FillReport>(None);
    msgbus::subscribe_any(raw_fill_pattern, raw_fill_handler.clone(), None);

    execution_engine.reconcile_execution_mass_status(&mass_status);

    msgbus::unsubscribe_any(raw_order_pattern, &raw_order_handler);
    msgbus::unsubscribe_any(raw_fill_pattern, &raw_fill_handler);

    let captured_orders = raw_order_saver.get_messages();
    let captured_fills = raw_fill_saver.get_messages();
    let order_exists = execution_engine
        .cache()
        .borrow()
        .order_exists(&client_order_id);
    assert!(!order_exists);
    assert_eq!(execution_engine.event_count(), 0);
    assert_eq!(execution_engine.report_count(), 1);
    assert_eq!(
        execution_engine.filtered_unclaimed_external_order_count(),
        1,
    );
    assert_eq!(captured_orders.len(), 1);
    assert_eq!(captured_orders[0], order_report);
    assert_eq!(captured_fills.len(), 1);
    assert_eq!(captured_fills[0], fill_report);
}

#[rstest]
fn test_reconcile_order_status_report_filter_keeps_claimed_external_order() {
    let mut execution_engine = execution_engine_with_unclaimed_external_order_filter(true);
    let instrument = audusd_sim();
    let strategy_id = StrategyId::from("MyStrategy-001");
    let client_order_id = ClientOrderId::from("O-CLAIMED-FILTER");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let mut instruments = HashSet::new();
    instruments.insert(instrument.id());
    execution_engine
        .register_external_order_claims(strategy_id, &instruments)
        .unwrap();

    let report = create_order_status_report(
        Some(client_order_id),
        VenueOrderId::from("V-CLAIMED-FILTER"),
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(50_000),
        Quantity::from(0),
    );

    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let order = cache
        .order(&client_order_id)
        .expect("claimed external order should be in cache");
    assert_eq!(order.strategy_id(), strategy_id);
    assert_eq!(order.status(), OrderStatus::Accepted);
    assert_eq!(
        execution_engine.filtered_unclaimed_external_order_count(),
        0,
    );
}

#[rstest]
fn test_reconcile_fill_report_filters_unclaimed_external_order() {
    let mut execution_engine = execution_engine_with_unclaimed_external_order_filter(true);
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-FILL-FILTER");
    let venue_order_id = VenueOrderId::from("V-FILL-FILTER");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let report = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-FILL-FILTER"),
        Quantity::from(50_000),
        Price::from("1.00000"),
    );

    execution_engine.reconcile_fill_report(&report);

    let cache = execution_engine.cache().borrow();
    assert!(!cache.order_exists(&client_order_id));
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 0,);
    assert_eq!(
        execution_engine.filtered_unclaimed_external_order_count(),
        1
    );
}

#[rstest]
fn test_reconcile_fill_report_filter_keeps_claimed_external_order() {
    let mut execution_engine = execution_engine_with_unclaimed_external_order_filter(true);
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-CLAIMED-FILL-FILTER");
    let venue_order_id = VenueOrderId::from("V-CLAIMED-FILL-FILTER");
    let strategy_id = StrategyId::from("MyStrategy-001");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let mut instruments = HashSet::new();
    instruments.insert(instrument.id());
    execution_engine
        .register_external_order_claims(strategy_id, &instruments)
        .unwrap();

    let report = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-CLAIMED-FILL-FILTER"),
        Quantity::from(50_000),
        Price::from("1.00000"),
    );

    execution_engine.reconcile_fill_report(&report);

    let cache = execution_engine.cache().borrow();
    let order = cache
        .order(&client_order_id)
        .expect("claimed external order should be in cache");
    assert_eq!(order.strategy_id(), strategy_id);
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(
        execution_engine.filtered_unclaimed_external_order_count(),
        0
    );
}

#[rstest]
fn test_reconcile_order_with_fills_filters_unclaimed_external_order() {
    let mut execution_engine = execution_engine_with_unclaimed_external_order_filter(true);
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-BUNDLED-FILTER");
    let venue_order_id = VenueOrderId::from("V-BUNDLED-FILTER");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let order_report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(50_000),
        Quantity::from(50_000),
    );
    let fill_report = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-BUNDLED-FILTER"),
        Quantity::from(50_000),
        Price::from("1.00000"),
    );

    execution_engine.reconcile_order_with_fills(&order_report, &[fill_report]);

    let cache = execution_engine.cache().borrow();
    assert!(!cache.order_exists(&client_order_id));
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 0,);
    assert_eq!(execution_engine.event_count(), 0);
    assert_eq!(
        execution_engine.filtered_unclaimed_external_order_count(),
        1,
    );
}

#[rstest]
fn test_reset_clears_filtered_unclaimed_external_order_count() {
    let mut execution_engine = execution_engine_with_unclaimed_external_order_filter(true);
    let instrument = audusd_sim();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let report = create_order_status_report(
        Some(ClientOrderId::from("O-RESET-FILTER")),
        VenueOrderId::from("V-RESET-FILTER"),
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(50_000),
        Quantity::from(0),
    );

    execution_engine.reconcile_order_status_report(&report);
    assert_eq!(
        execution_engine.filtered_unclaimed_external_order_count(),
        1,
    );

    execution_engine.reset();

    assert_eq!(
        execution_engine.filtered_unclaimed_external_order_count(),
        0,
    );
}

fn execution_engine_with_unclaimed_external_order_filter(
    filter_unclaimed_external_orders: bool,
) -> ExecutionEngine {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        filter_unclaimed_external_orders,
        ..Default::default()
    };
    ExecutionEngine::new(clock, cache, Some(config))
}

#[rstest]
fn test_reconcile_order_status_report_creates_external_order_accepted(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let report = create_order_status_report(
        None,
        VenueOrderId::from("V-EXT-002"),
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(50_000),
        Quantity::from(0),
    );

    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let client_order_id = ClientOrderId::from("V-EXT-002");
    let order = cache
        .order(&client_order_id)
        .expect("external order should be in cache");
    assert_eq!(order.status(), OrderStatus::Accepted);
    assert_eq!(order.quantity(), Quantity::from(50_000));
}

#[rstest]
fn test_reconcile_order_status_report_external_order_bootstraps_own_book() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        manage_own_order_books: true,
        ..Default::default()
    };
    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let report = create_order_status_report(
        Some(ClientOrderId::from("external-open-001")),
        VenueOrderId::from("V-EXT-OWN-001"),
        instrument.id(),
        OrderStatus::Accepted,
        Quantity::from(50_000),
        Quantity::from(0),
    );

    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let order = cache
        .order(&ClientOrderId::from("external-open-001"))
        .expect("external order should be in cache");
    let own_book = cache
        .try_own_order_book(&instrument.id())
        .expect("own book should be initialized for external open order");

    assert_eq!(order.status(), OrderStatus::Accepted);
    assert!(own_book.is_order_in_book(&order.client_order_id()));
    assert_eq!(
        own_book.bid_client_order_ids(),
        vec![order.client_order_id()]
    );
    assert!(own_book.ask_client_order_ids().is_empty());
}

#[rstest]
fn test_reconcile_order_status_report_external_order_uses_claimed_strategy(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let strategy_id = StrategyId::from("MyStrategy-001");
    let mut instruments = HashSet::new();
    instruments.insert(instrument.id());
    execution_engine
        .register_external_order_claims(strategy_id, &instruments)
        .unwrap();

    let report = create_order_status_report(
        Some(ClientOrderId::from("adl_autoclose-001")),
        VenueOrderId::from("V-EXT-003"),
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    );

    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let order = cache
        .order(&ClientOrderId::from("adl_autoclose-001"))
        .expect("external order should be in cache");
    assert_eq!(order.strategy_id(), strategy_id);
    assert_eq!(order.status(), OrderStatus::Filled);
}

#[rstest]
fn test_reconcile_order_status_report_external_order_adds_venue_order_id_index(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let report = create_order_status_report(
        Some(ClientOrderId::from("settlement-001")),
        VenueOrderId::from("V-EXT-004"),
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    );

    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let resolved = cache.client_order_id(&VenueOrderId::from("V-EXT-004"));
    assert_eq!(resolved, Some(&ClientOrderId::from("settlement-001")));
}

#[rstest]
fn test_reconcile_order_status_report_external_order_skipped_without_instrument(
    mut execution_engine: ExecutionEngine,
) {
    let report = create_order_status_report(
        Some(ClientOrderId::from("autoclose-999")),
        VenueOrderId::from("V-EXT-999"),
        audusd_sim().id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    );

    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    assert!(!cache.order_exists(&ClientOrderId::from("autoclose-999")));
}

#[rstest]
fn test_reconcile_order_with_fills_creates_external_with_real_fill(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let client_order_id = ClientOrderId::from("adl_autoclose-001");
    let venue_order_id = VenueOrderId::from("V-BUNDLED-001");
    let trade_id = TradeId::from("T-REAL-001");

    let order_report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    );

    let fill_report = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        trade_id,
        Quantity::from(100_000),
        Price::from("1.00000"),
    );

    execution_engine.reconcile_order_with_fills(&order_report, &[fill_report]);

    let cache = execution_engine.cache().borrow();
    let order = cache
        .order(&client_order_id)
        .expect("external order should be in cache");
    assert_eq!(order.status(), OrderStatus::Filled);
    // Real fill metadata is preserved instead of an inferred trade ID.
    assert_eq!(order.trade_ids().len(), 1);
    assert_eq!(*order.trade_ids()[0], trade_id);
}

#[rstest]
fn test_reconcile_order_with_fills_infers_residual_gap(mut execution_engine: ExecutionEngine) {
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let client_order_id = ClientOrderId::from("adl_autoclose-002");
    let venue_order_id = VenueOrderId::from("V-BUNDLED-002");
    let real_trade_id = TradeId::from("T-REAL-002");

    let order_report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    );

    // Real fill covers only 70k of the 100k filled_qty; the engine must infer
    // a 30k fill to bring the order to its venue-reported terminal state.
    let real_fill = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        real_trade_id,
        Quantity::from(70_000),
        Price::from("1.00000"),
    );

    execution_engine.reconcile_order_with_fills(&order_report, &[real_fill]);

    let cache = execution_engine.cache().borrow();
    let order = cache
        .order(&client_order_id)
        .expect("external order should be in cache");
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), Quantity::from(100_000));
    assert_eq!(order.trade_ids().len(), 2);
    assert!(order.trade_ids().iter().any(|id| **id == real_trade_id));
}

#[rstest]
#[case::pending_cancel_residual(OrderStatus::PendingCancel, &[10_000], Some(30_000), false)]
#[case::pending_update_residual(OrderStatus::PendingUpdate, &[10_000], Some(30_000), false)]
#[case::pending_cancel_status_only(OrderStatus::PendingCancel, &[], Some(40_000), false)]
#[case::pending_update_full(OrderStatus::PendingUpdate, &[40_000], None, false)]
#[case::pending_cancel_fills_ahead(OrderStatus::PendingCancel, &[25_000, 25_000], None, false)]
#[case::pending_cancel_authoritative(OrderStatus::PendingCancel, &[10_000], None, true)]
fn test_reconcile_order_closes_pending_order_at_reduced_qty(
    mut execution_engine: ExecutionEngine,
    #[case] pending_status: OrderStatus,
    #[case] real_fill_qtys: &[u32],
    #[case] inferred_fill_qty: Option<u32>,
    #[case] requires_authoritative_fills: bool,
) {
    if requires_authoritative_fills {
        execution_engine
            .register_client(Box::new(LifecycleExecutionClient {
                client_id: ClientId::from("STUB"),
                error_message: None,
                calls: Rc::new(RefCell::new(Vec::new())),
                connected: true,
                requires_authoritative_fills: true,
            }))
            .unwrap();
    }

    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let venue_order_id = order.venue_order_id().unwrap();
    let account_id = order.account_id().unwrap();

    let pending = match pending_status {
        OrderStatus::PendingCancel => OrderEventAny::PendingCancel(build_order_pending_cancel(
            order.trader_id(),
            order.strategy_id(),
            instrument.id(),
            client_order_id,
            account_id,
            Some(venue_order_id),
        )),
        OrderStatus::PendingUpdate => OrderEventAny::PendingUpdate(build_order_pending_update(
            order.trader_id(),
            order.strategy_id(),
            instrument.id(),
            client_order_id,
            account_id,
            Some(venue_order_id),
        )),
        _ => unreachable!(),
    };

    execution_engine.process(&pending);
    assert_eq!(
        cached_order_or(&execution_engine, &order).status(),
        pending_status,
    );

    let reported_qty = Quantity::from(40_000);
    let mut report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Filled,
        reported_qty,
        reported_qty,
    );
    report.order_type = order.order_type();

    let fills: Vec<_> = real_fill_qtys
        .iter()
        .enumerate()
        .map(|(i, &qty)| {
            create_fill_report(
                instrument.id(),
                Some(client_order_id),
                venue_order_id,
                TradeId::new(format!("T-REAL-{i}")),
                Quantity::from(qty),
                Price::from("1.00000"),
            )
        })
        .collect();

    if fills.is_empty() {
        execution_engine.reconcile_order_status_report(&report);
    } else {
        execution_engine.reconcile_order_with_fills(&report, &fills);
    }

    let filled_qty =
        Quantity::from(real_fill_qtys.iter().sum::<u32>() + inferred_fill_qty.unwrap_or_default());

    let (status, quantity) = if filled_qty == reported_qty {
        (OrderStatus::Filled, reported_qty)
    } else {
        (pending_status, order.quantity())
    };

    let event_count = {
        let cache = execution_engine.cache().borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(
            (
                order.status(),
                order.quantity(),
                order.filled_qty(),
                order.leaves_qty()
            ),
            (status, quantity, filled_qty, quantity - filled_qty),
        );
        assert_eq!(cache.is_order_closed(&client_order_id), status.is_closed());
        let position = cache.position(&order.position_id().unwrap()).unwrap();
        assert_eq!(position.quantity, filled_qty);

        let applied_fills: Vec<_> = order
            .events()
            .into_iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill),
                _ => None,
            })
            .collect();

        assert_eq!(
            applied_fills.len(),
            fills.len() + usize::from(inferred_fill_qty.is_some())
        );

        for (applied, report) in applied_fills.iter().zip(&fills) {
            assert_eq!(
                (
                    applied.trade_id,
                    applied.last_qty,
                    applied.last_px,
                    applied.commission
                ),
                (
                    report.trade_id,
                    report.last_qty,
                    report.last_px,
                    Some(report.commission)
                ),
            );
        }

        if let Some(inferred_fill_qty) = inferred_fill_qty {
            assert_eq!(
                applied_fills.last().unwrap().last_qty,
                Quantity::from(inferred_fill_qty)
            );
            assert!(matches!(order.last_event(), OrderEventAny::Updated(_)));
        }

        order.event_count()
    };

    execution_engine.reconcile_order_with_fills(&report, &fills);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.event_count(), event_count);
    assert_eq!(
        cache
            .position(&order.position_id().unwrap())
            .unwrap()
            .quantity,
        filled_qty
    );
}

#[rstest]
fn test_reconcile_order_with_fills_uses_cached_order_side_when_status_side_missing(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-LOCAL-001");
    let venue_order_id = VenueOrderId::from("V-LOCAL-001");

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, AccountId::test_default());
    execution_engine.process(&submitted);
    let accepted = TestOrderEventStubs::accepted(&order, AccountId::test_default(), venue_order_id);
    execution_engine.process(&accepted);

    let mut order_report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    );
    order_report.order_side = None;
    let mut fill = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-LOCAL-001"),
        Quantity::from(100_000),
        Price::from("1.00000"),
    );
    fill.order_side = OrderSide::Sell;

    execution_engine.reconcile_order_with_fills(&order_report, &[fill]);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), Quantity::from(100_000));
    assert_eq!(order.trade_ids().len(), 1);
    assert_eq!(*order.trade_ids()[0], TradeId::from("T-LOCAL-001"));
    let OrderEventAny::Filled(filled) = order.last_event() else {
        panic!("expected final fill event");
    };
    assert_eq!(filled.order_side, OrderSide::Buy);
}

#[rstest]
#[case::bundled(false, true)]
#[case::separate(false, false)]
#[case::known_companion(true, true)]
fn test_reconcile_stale_order_with_fills_preserves_newer_fills(
    mut execution_engine: ExecutionEngine,
    #[case] companion_known: bool,
    #[case] bundled: bool,
    #[values(true, false)] include_client_id: bool,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let venue_order_id = VenueOrderId::from("V-001");
    let mut newer_fill = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-NEWER"),
        Quantity::from(60_000),
        Price::from("1.10000"),
    );
    newer_fill.ts_event = UnixNanos::from(2_000_000);
    newer_fill.commission = Money::from("0.60 USD");
    let mut companion_fill = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-EARLIER"),
        Quantity::from(10_000),
        Price::from("1.00000"),
    );
    companion_fill.commission = Money::from("0.10 USD");
    if companion_known {
        execution_engine.reconcile_fill_report(&companion_fill);
    }

    execution_engine.reconcile_fill_report(&newer_fill);
    let report = create_order_status_report(
        include_client_id.then_some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::PartiallyFilled,
        Quantity::from(100_000),
        Quantity::from(10_000),
    );
    let bundle =
        ExecutionReport::OrderWithFills(Box::new(report.clone()), vec![companion_fill.clone()]);

    for _ in 0..2 {
        if bundled {
            execution_engine.reconcile_execution_report(&bundle);
        } else {
            execution_engine.reconcile_order_status_report(&report);
            execution_engine.reconcile_fill_report(&companion_fill);
        }
    }

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();

    let fills = order
        .events()
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill),
            _ => None,
        })
        .collect::<Vec<_>>();

    let positions = cache.positions_open(None, Some(&instrument.id()), None, None, None);
    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(order.filled_qty(), Quantity::from(70_000));
    assert_eq!(order.voided_qty(), Quantity::from(0));
    assert_eq!(order.leaves_qty(), Quantity::from(30_000));
    assert_eq!(order.trade_ids().len(), 2);
    assert_eq!(fills.len(), 2);

    for report in [&newer_fill, &companion_fill] {
        let fill = fills
            .iter()
            .find(|fill| fill.trade_id == report.trade_id)
            .unwrap();
        assert_eq!(fill.last_qty, report.last_qty);
        assert_eq!(fill.last_px, report.last_px);
        assert_eq!(fill.commission, Some(report.commission));
        assert_eq!(fill.ts_event, report.ts_event);
    }

    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from(70_000));
    assert_eq!(positions[0].fill_voids.len(), 0);
    assert_eq!(positions[0].commissions(), vec![Money::from("0.70 USD")]);
}

#[rstest]
fn test_reconcile_stale_empty_bundle_without_cached_instrument_preserves_fills(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = InstrumentAny::from(audusd_sim());
    let venue_order_id = VenueOrderId::from("V-001");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, AccountId::test_default(), venue_order_id);
    order.apply(accepted).unwrap();
    let fill = OrderFilledTestBuilder::new(&order, &instrument)
        .trade_id(TradeId::from("T-RETAINED"))
        .last_qty(Quantity::from(70_000))
        .build();

    let OrderEventAny::Filled(filled) = &fill else {
        panic!("expected fill event");
    };

    let position = Position::new(&instrument, filled.clone());
    order.apply(fill).unwrap();
    let client_order_id = order.client_order_id();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order, None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    let report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::PartiallyFilled,
        Quantity::from(100_000),
        Quantity::from(10_000),
    );

    for _ in 0..2 {
        execution_engine.reconcile_order_with_fills(&report, &[]);
    }

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert!(cache.instrument(&instrument.id()).is_none());
    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(order.filled_qty(), Quantity::from(70_000));
    assert_eq!(order.voided_qty(), Quantity::from(0));
    assert_eq!(order.leaves_qty(), Quantity::from(30_000));
    assert_eq!(order.trade_ids(), vec![&TradeId::from("T-RETAINED")]);
    let position = cache.position(&position.id).unwrap();
    assert_eq!(position.quantity, Quantity::from(70_000));
    assert_eq!(position.fill_voids.len(), 0);
}

#[rstest]
#[case::snapshot(OrderStatus::Canceled, true, 20_000, 30_000)]
#[case::streamed_void(OrderStatus::Voided, false, 50_000, 0)]
fn test_reconcile_paired_fills_before_authorized_void_correction(
    mut execution_engine: ExecutionEngine,
    #[case] report_status: OrderStatus,
    #[case] is_snapshot: bool,
    #[case] expected_voided_qty: u64,
    #[case] expected_leaves_qty: u64,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let venue_order_id = VenueOrderId::from("V-001");
    let initial_fill = OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        client_order_id,
        venue_order_id,
        AccountId::test_default(),
        TradeId::from("T-BUNDLED-INITIAL"),
        order.order_side(),
        order.order_type(),
        Quantity::from(60_000),
        Price::from("1.00000"),
        instrument.quote_currency(),
        LiquiditySide::Taker,
        None,
        None,
    ));
    execution_engine.process(&initial_fill);
    let position_id = *execution_engine
        .cache()
        .borrow()
        .position_ids(None, None, None, None)
        .iter()
        .next()
        .expect("initial fill should open a position");
    let companion_fill = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-BUNDLED-COMPANION"),
        Quantity::from(10_000),
        Price::from("1.00000"),
    );
    let report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        report_status,
        Quantity::from(100_000),
        Quantity::from(50_000),
    );

    let report = if is_snapshot {
        let mut mass_status = ExecutionMassStatus::new(
            ClientId::from("SIM"),
            AccountId::test_default(),
            Venue::from("SIM"),
            UnixNanos::from(2_000_000),
            None,
        );

        mass_status.add_order_reports(vec![report]);
        mass_status.add_fill_reports(vec![companion_fill]);

        ExecutionReport::MassStatus(Box::new(mass_status))
    } else {
        ExecutionReport::OrderWithFills(Box::new(report), vec![companion_fill])
    };

    execution_engine.reconcile_execution_report(&report);
    execution_engine.reconcile_execution_report(&report);

    let cache = execution_engine.cache().borrow();
    let corrected_order = cache.order(&client_order_id).unwrap();
    let corrected_position = cache.position(&position_id).unwrap();
    assert_eq!(corrected_order.status(), report_status);
    assert_eq!(corrected_order.filled_qty(), Quantity::from(50_000));
    assert_eq!(
        corrected_order.voided_qty(),
        Quantity::from(expected_voided_qty)
    );
    assert_eq!(
        corrected_order.leaves_qty(),
        Quantity::from(expected_leaves_qty)
    );
    assert_eq!(corrected_position.quantity, Quantity::from(50_000));
    assert_eq!(corrected_position.fill_voids.len(), 2);
}

#[rstest]
fn test_reconcile_order_with_fills_suppresses_canceled_for_superseded_leg(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-BUNDLED-REPLACED");
    let old_venue_order_id = VenueOrderId::from("V-BUNDLED-OLD");
    let new_venue_order_id = VenueOrderId::from("V-BUNDLED-NEW");
    let account_id = AccountId::test_default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(&order, account_id));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        account_id,
        old_venue_order_id,
    ));
    execution_engine.process(&OrderEventAny::PendingUpdate(build_order_pending_update(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        client_order_id,
        account_id,
        Some(old_venue_order_id),
    )));
    execution_engine.process(&OrderEventAny::Updated(build_order_updated(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        client_order_id,
        order.quantity(),
        Some(new_venue_order_id),
        Some(account_id),
        order.price(),
        None,
        None,
        false,
    )));

    let report = create_order_status_report(
        Some(client_order_id),
        old_venue_order_id,
        instrument.id(),
        OrderStatus::Canceled,
        Quantity::from(100_000),
        Quantity::from(20_000),
    );
    let fill = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        old_venue_order_id,
        TradeId::from("T-BUNDLED-OLD"),
        Quantity::from(10_000),
        Price::from("1.00000"),
    );

    execution_engine.reconcile_order_with_fills(&report, &[fill]);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(order.venue_order_id(), Some(new_venue_order_id));
    assert_eq!(order.filled_qty(), Quantity::from(10_000));
}

#[rstest]
fn test_reconcile_order_with_fills_applies_terminal_without_cached_instrument(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-BUNDLED-NO-INSTRUMENT");
    let venue_order_id = VenueOrderId::from("V-BUNDLED-NO-INSTRUMENT");
    let account_id = AccountId::test_default();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(&order, account_id));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        account_id,
        venue_order_id,
    ));
    let report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Canceled,
        Quantity::from(100_000),
        Quantity::from(0),
    );
    execution_engine.reconcile_order_with_fills(&report, &[]);

    let cache = execution_engine.cache().borrow();
    assert_eq!(
        cache.order(&client_order_id).unwrap().status(),
        OrderStatus::Canceled,
    );
}

#[rstest]
fn test_reconcile_order_with_fills_defers_terminal_with_companion_fill_without_cached_instrument(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-BUNDLED-NO-INSTRUMENT-FILL");
    let venue_order_id = VenueOrderId::from("V-BUNDLED-NO-INSTRUMENT-FILL");
    let account_id = AccountId::test_default();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(&order, account_id));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        account_id,
        venue_order_id,
    ));
    let report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Canceled,
        Quantity::from(100_000),
        Quantity::from(10_000),
    );
    let fill = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-BUNDLED-NO-INSTRUMENT-FILL"),
        Quantity::from(10_000),
        Price::from("1.00000"),
    );

    execution_engine.reconcile_order_with_fills(&report, &[fill]);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.status(), OrderStatus::Accepted);
    assert_eq!(order.filled_qty(), Quantity::from(0));
}

#[rstest]
fn test_reconcile_order_with_fills_triggers_before_companion_fill(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    let client_order_id = ClientOrderId::from("O-BUNDLED-TRIGGERED");
    let venue_order_id = VenueOrderId::from("V-BUNDLED-TRIGGERED");
    let account_id = AccountId::test_default();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .trigger_price(Price::from("0.99000"))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(&order, account_id));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        account_id,
        venue_order_id,
    ));
    let mut report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Triggered,
        Quantity::from(100_000),
        Quantity::from(0),
    );
    report.trigger_price = order.trigger_price();
    let fill = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-BUNDLED-TRIGGERED"),
        Quantity::from(10_000),
        Price::from("1.00000"),
    );

    execution_engine.reconcile_order_with_fills(&report, &[fill]);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.is_triggered(), Some(true));
    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(order.filled_qty(), Quantity::from(10_000));
}

#[rstest]
#[case(OrderStatus::Canceled)]
#[case(OrderStatus::Expired)]
fn test_reconcile_order_with_fills_emits_terminal_event_for_external(
    mut execution_engine: ExecutionEngine,
    #[case] terminal_status: OrderStatus,
) {
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let client_order_id = ClientOrderId::from("autoclose-terminal-001");
    let venue_order_id = VenueOrderId::from("V-TERMINAL-001");

    let order_report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        terminal_status,
        Quantity::from(100_000),
        Quantity::from(0),
    );

    execution_engine.reconcile_order_with_fills(&order_report, &[]);

    let cache = execution_engine.cache().borrow();
    let order = cache
        .order(&client_order_id)
        .expect("external order should be in cache");
    assert_eq!(order.status(), terminal_status);
    assert!(order.is_closed());
    assert_eq!(order.filled_qty(), Quantity::from(0));
    assert_eq!(order.last_event().venue_order_id(), Some(venue_order_id));
    assert_eq!(
        order.last_event().account_id(),
        Some(order_report.account_id)
    );
}

#[rstest]
#[case::valid(false)]
#[case::zero_then_valid(true)]
fn test_reconcile_order_with_fills_applies_multiple_fills(
    mut execution_engine: ExecutionEngine,
    #[case] zero_first: bool,
) {
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let client_order_id = ClientOrderId::from("adl_autoclose-multi");
    let venue_order_id = VenueOrderId::from("V-MULTI-001");
    let trade_id_a = TradeId::from("T-MULTI-A");
    let trade_id_b = TradeId::from("T-MULTI-B");

    let order_report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    );

    let fill_a = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        trade_id_a,
        Quantity::from(30_000),
        Price::from("1.00000"),
    );
    let fill_b = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        trade_id_b,
        Quantity::from(70_000),
        Price::from("1.00000"),
    );

    let mut fills = Vec::new();

    if zero_first {
        let mut zero = fill_a.clone();
        zero.last_qty = Quantity::zero(0);
        zero.commission = Money::from("123.45 USD");
        fills.push(zero);
    }

    fills.extend([fill_a, fill_b]);

    execution_engine.reconcile_order_with_fills(&order_report, &fills);

    let cache = execution_engine.cache().borrow();
    let order = cache
        .order(&client_order_id)
        .expect("external order should be in cache");
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), Quantity::from(100_000));
    // Both real trade IDs are preserved; no inferred fill is generated because
    // sum(real fills) == report.filled_qty.
    assert_eq!(order.trade_ids().len(), 2);
    assert!(order.trade_ids().iter().any(|id| **id == trade_id_a));
    assert!(order.trade_ids().iter().any(|id| **id == trade_id_b));
    assert_eq!(
        order.commissions().get(&Currency::USD()),
        Some(&Money::from("0.20 USD"))
    );
}

#[rstest]
fn test_reconcile_order_with_fills_empty_fills_infers_full_quantity(
    mut execution_engine: ExecutionEngine,
) {
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let client_order_id = ClientOrderId::from("adl_autoclose-empty");
    let venue_order_id = VenueOrderId::from("V-EMPTY-001");

    let order_report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    );

    execution_engine.reconcile_order_with_fills(&order_report, &[]);

    let cache = execution_engine.cache().borrow();
    let order = cache
        .order(&client_order_id)
        .expect("external order should be in cache");
    // With no real fills, the gap path infers a single fill for the entire
    // reported quantity so the order reaches its venue-reported terminal state.
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), Quantity::from(100_000));
    assert_eq!(order.trade_ids().len(), 1);
}

// Drives a future to completion without an executor. Suitable for futures that
// are `Ready` on first poll (e.g., `Cache::cache_all` with `database: None`).
fn poll_to_completion<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    loop {
        if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return out;
        }
    }
}

#[rstest]
#[case::own_books_enabled(true)]
#[case::own_books_disabled(false)]
fn test_load_cache_without_database(#[case] manage_own_order_books: bool) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        manage_own_order_books,
        ..Default::default()
    };
    let mut engine = ExecutionEngine::new(clock, cache, Some(config));

    let instrument = audusd_sim();
    engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from("O-20240101-000000-001-001-1"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let order_id = order.client_order_id();

    {
        let mut cache = engine.cache().borrow_mut();
        cache.update_own_order_book(&order);
        cache.add_order(order, None, None, true).unwrap();
    }

    poll_to_completion(engine.load_cache()).expect("load_cache should not panic");

    let cache = engine.cache().borrow();
    assert!(cache.orders(None, None, None, None, None).is_empty());
    assert_eq!(
        cache
            .own_order_book(&instrument.id)
            .map(|book| book.bid_client_order_ids()),
        (!manage_own_order_books).then(|| vec![order_id])
    );
}

#[rstest]
#[case::fresh_start(false)]
#[case::reload(true)]
fn test_load_cache_rebuilds_own_books_from_persisted_orders(#[case] seed_own_books: bool) {
    let instrument = audusd_sim();
    let instrument_any = InstrumentAny::CurrencyPair(instrument.clone());
    let account_id = AccountId::test_default();

    let accept = |mut order: OrderAny, venue_order_id: &str| {
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                account_id,
                VenueOrderId::from(venue_order_id),
            ))
            .unwrap();
        order
    };

    let mut open_limit = accept(
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from("O-OPEN"))
            .side(OrderSide::Buy)
            .price(Price::from("1.00000"))
            .quantity(Quantity::from(100_000))
            .build(),
        "V-OPEN",
    );
    let partial_fill = OrderFilledTestBuilder::new(&open_limit, &instrument_any)
        .last_qty(Quantity::from(40_000))
        .build();
    open_limit.apply(partial_fill).unwrap();

    let open_ask = accept(
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from("O-ASK"))
            .side(OrderSide::Sell)
            .price(Price::from("1.00030"))
            .quantity(Quantity::from(80_000))
            .build(),
        "V-ASK",
    );
    let mut closed_limit = accept(
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from("O-CLOSED"))
            .side(OrderSide::Sell)
            .price(Price::from("1.00010"))
            .quantity(Quantity::from(100_000))
            .build(),
        "V-CLOSED",
    );
    let full_fill = OrderFilledTestBuilder::new(&closed_limit, &instrument_any).build();
    closed_limit.apply(full_fill).unwrap();

    let ioc_limit = accept(
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from("O-IOC"))
            .side(OrderSide::Sell)
            .price(Price::from("1.00020"))
            .quantity(Quantity::from(100_000))
            .time_in_force(TimeInForce::Ioc)
            .build(),
        "V-IOC",
    );
    let market = accept(
        OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id)
            .client_order_id(ClientOrderId::from("O-MARKET"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(100_000))
            .build(),
        "V-MARKET",
    );

    let (database, control) = FailNthAddOrderDatabase::create();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::new(None, Some(Box::new(database)))));

    let config = ExecutionEngineConfig {
        manage_own_order_books: true,
        ..Default::default()
    };

    let mut engine = ExecutionEngine::new(clock, cache, Some(config));
    let stale_instrument_id = gbpusd_sim().id;
    if seed_own_books {
        let stale_orders = [instrument.id, stale_instrument_id].map(|instrument_id| {
            let id = format!("STALE-{instrument_id}");
            accept(
                OrderTestBuilder::new(OrderType::Limit)
                    .instrument_id(instrument_id)
                    .client_order_id(ClientOrderId::from(id.as_str()))
                    .side(OrderSide::Buy)
                    .price(Price::from("0.99900"))
                    .quantity(Quantity::from(25_000))
                    .build(),
                &id,
            )
        });

        let stale_order_ids = stale_orders.each_ref().map(|order| order.client_order_id());
        control.set_orders(stale_orders);
        poll_to_completion(engine.load_cache()).unwrap();

        let cache = engine.cache().borrow();
        for (instrument_id, order_id) in [instrument.id, stale_instrument_id]
            .into_iter()
            .zip(stale_order_ids)
        {
            let book = cache.try_own_order_book(&instrument_id).unwrap();
            assert_eq!(book.bid_client_order_ids(), vec![order_id]);
        }
    }

    control.set_orders([open_limit, open_ask, closed_limit, ioc_limit, market]);

    for _ in 0..2 {
        poll_to_completion(engine.load_cache()).unwrap();

        let cache = engine.cache().borrow();
        let own_book = cache.try_own_order_book(&instrument.id).unwrap();
        assert_eq!(
            own_book.bid_client_order_ids(),
            vec![ClientOrderId::from("O-OPEN")]
        );
        assert_eq!(
            own_book.ask_client_order_ids(),
            vec![ClientOrderId::from("O-ASK")]
        );

        let bids = own_book.bids_as_map(None, None, None);
        assert_eq!(bids.len(), 1);
        let bid = &bids[&dec!(1.00000)];
        assert_eq!(bid.len(), 1);
        assert_eq!(bid[0].price, Price::from("1.00000"));
        assert_eq!(bid[0].size, Quantity::from(60_000));
        assert_eq!(bid[0].status, OrderStatus::PartiallyFilled);

        let asks = own_book.asks_as_map(None, None, None);
        assert_eq!(asks.len(), 1);
        let ask = &asks[&dec!(1.00030)];
        assert_eq!(ask.len(), 1);
        assert_eq!(ask[0].price, Price::from("1.00030"));
        assert_eq!(ask[0].size, Quantity::from(80_000));
        assert_eq!(ask[0].status, OrderStatus::Accepted);

        assert!(cache.own_order_book(&stale_instrument_id).is_none());
    }
}

#[rstest]
#[case::alpha_first(false)]
#[case::bravo_first(true)]
fn test_load_cache_preserves_client_accounts_with_database(#[case] reversed: bool) {
    let venue = Venue::from("SIM");
    let alpha_id = ClientId::from("ALPHA");
    let bravo_id = ClientId::from("BRAVO");
    let alpha_account_id = AccountId::from("SIM-001");
    let bravo_account_id = AccountId::from("SIM-002");
    let alpha_account = cash_account_for(alpha_account_id);
    let bravo_account = cash_account_for(bravo_account_id);
    let (database, control) = FailNthAddOrderDatabase::create();
    control.set_accounts([
        AccountAny::Cash(alpha_account),
        AccountAny::Cash(bravo_account),
    ]);
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::new(None, Some(Box::new(database)))));
    let mut engine = ExecutionEngine::new(clock, cache, None);
    let mut clients = vec![
        StubExecutionClient::new(alpha_id, alpha_account_id, venue, OmsType::Netting, None),
        StubExecutionClient::new(bravo_id, bravo_account_id, venue, OmsType::Netting, None),
    ];

    if reversed {
        clients.reverse();
    }

    for client in clients {
        engine.register_client(Box::new(client)).unwrap();
    }

    poll_to_completion(engine.load_cache()).unwrap();

    let cache = engine.cache().borrow();

    let resolve = |client_id: &ClientId| {
        cache
            .account_id_for_client(client_id)
            .and_then(|account_id| cache.account(account_id))
            .map(|account| account.id())
    };

    assert_eq!(resolve(&alpha_id), Some(alpha_account_id));
    assert_eq!(resolve(&bravo_id), Some(bravo_account_id));
    assert_eq!(cache.account_id(&venue), None);
    assert!(cache.account_for_venue(&venue).is_none());
}

// Regression for #3981: a parent OTO fill linking `position_id` to a contingent
// child triggered nested `RefCell` borrows in `handle_order_fill`: the outer
// `cache.order_mut(...)` write handle was still alive when `add_position_id`
// took a fresh `borrow_mut` on the cache.
#[rstest]
fn test_handle_order_fill_oto_links_position_to_contingent_children(
    mut execution_engine: ExecutionEngine,
) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let account_id = AccountId::test_default();
    let instrument = audusd_sim();
    let parent_id = ClientOrderId::from("O-20240101-000000-001-001-1");
    let child_id = ClientOrderId::from("O-20240101-000000-001-001-2");

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        account_id,
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();

    let parent_order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .build();

    let child_order = OrderTestBuilder::new(OrderType::StopMarket)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from("0.95"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![parent_id])
        .parent_order_id(parent_id)
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(
            parent_order.clone(),
            None,
            Some(ClientId::from("STUB")),
            true,
        )
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(child_order, None, Some(ClientId::from("STUB")), true)
        .unwrap();

    let submitted = TestOrderEventStubs::submitted(&parent_order, account_id);
    execution_engine.process(&submitted);

    let filled = TestOrderEventStubs::filled(
        &parent_order,
        &instrument.into(),
        Some(TradeId::new("E-19700101-000000-001-001-0")),
        None,
        None,
        None,
        None,
        None,
        None,
        Some(account_id),
    );
    execution_engine.process(&filled);

    let cache = execution_engine.cache().borrow();
    let position_ids = cache.position_ids(None, None, None, None);
    assert_eq!(position_ids.len(), 1);
    let position_id = *position_ids.iter().next().unwrap();

    let cached_child = cache.order(&child_id).expect("child order in cache");
    assert_eq!(
        cached_child.position_id(),
        Some(position_id),
        "OTO child order must inherit the parent's position id",
    );
    assert_eq!(
        cache.position_id(&child_id),
        Some(&position_id),
        "Cache index must map the contingent child to the new position id",
    );
}

#[rstest]
fn test_start_propagates_to_registered_clients(
    mut execution_engine: ExecutionEngine,
    stub_client: StubExecutionClient,
) {
    // Counter handles inside the stub are `Rc<Cell<_>>`, so a pre-registration
    // clone keeps a view of the boxed-and-moved client's counters.
    let client_id = stub_client.client_id();
    let counts = stub_client.clone();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine.start();

    let client = execution_engine
        .get_client(&client_id)
        .expect("registered client must be discoverable");
    assert!(
        client.is_connected(),
        "engine.start should mark the registered client connected"
    );
    assert_eq!(
        counts.start_count(),
        1,
        "engine.start should call client.start exactly once"
    );
}

#[rstest]
fn test_stop_propagates_to_registered_clients(
    mut execution_engine: ExecutionEngine,
    stub_client: StubExecutionClient,
) {
    let client_id = stub_client.client_id();
    let counts = stub_client.clone();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine.start();
    execution_engine.stop();

    let client = execution_engine
        .get_client(&client_id)
        .expect("registered client must be discoverable");
    assert!(
        !client.is_connected(),
        "engine.stop should mark the registered client disconnected"
    );
    assert_eq!(counts.start_count(), 1);
    assert_eq!(
        counts.stop_count(),
        1,
        "engine.stop should call client.stop exactly once"
    );
}

#[rstest]
fn test_stop_clients_propagates_to_registered_clients(
    mut execution_engine: ExecutionEngine,
    stub_client: StubExecutionClient,
) {
    let counts = stub_client.clone();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine.start();
    execution_engine.stop_clients();

    assert_eq!(
        counts.stop_count(),
        1,
        "stop_clients should call client.stop exactly once"
    );
}

#[rstest]
fn test_reset_propagates_to_registered_clients(
    mut execution_engine: ExecutionEngine,
    stub_client: StubExecutionClient,
) {
    let counts = stub_client.clone();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine.reset();

    assert_eq!(
        counts.reset_count(),
        1,
        "engine.reset should call client.reset exactly once"
    );
}

#[rstest]
fn test_reset_clears_cache_state(mut execution_engine: ExecutionEngine) {
    let account: AccountAny = CashAccount::default().into();
    let account_id = account.id();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(account)
        .unwrap();

    execution_engine.reset();

    assert!(
        execution_engine
            .cache()
            .borrow()
            .account(&account_id)
            .is_none()
    );
}

#[rstest]
fn test_dispose_propagates_to_registered_clients(
    mut execution_engine: ExecutionEngine,
    stub_client: StubExecutionClient,
) {
    let counts = stub_client.clone();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine.dispose();

    assert_eq!(
        counts.dispose_count(),
        1,
        "engine.dispose should call client.dispose exactly once"
    );
}

#[rstest]
fn test_lifecycle_propagates_to_default_client(mut execution_engine: ExecutionEngine) {
    let stub = StubExecutionClient::new(
        ClientId::from("DEFAULT"),
        AccountId::from("TEST-ACCOUNT"),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    let counts = stub.clone();
    execution_engine.register_default_client(Box::new(stub));

    execution_engine.start();
    execution_engine.stop();
    execution_engine.reset();
    execution_engine.dispose();

    assert_eq!(
        counts.start_count(),
        1,
        "default client should receive start"
    );
    assert_eq!(counts.stop_count(), 1, "default client should receive stop");
    assert_eq!(
        counts.reset_count(),
        1,
        "default client should receive reset"
    );
    assert_eq!(
        counts.dispose_count(),
        1,
        "default client should receive dispose"
    );
}

#[rstest]
fn test_repeated_stop_invokes_client_each_time(
    mut execution_engine: ExecutionEngine,
    stub_client: StubExecutionClient,
) {
    // Mirrors the backtest teardown sequence (end -> reset -> dispose),
    // where the engine does not guard at the engine level and adapters must
    // guard internally per the trait contract on `ExecutionClient::stop`.
    let counts = stub_client.clone();
    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();

    execution_engine.start();
    execution_engine.stop();
    execution_engine.stop();
    execution_engine.dispose();

    assert_eq!(counts.start_count(), 1);
    assert_eq!(
        counts.stop_count(),
        2,
        "engine.stop should propagate on every call"
    );
    assert_eq!(counts.dispose_count(), 1);
}

#[rstest]
fn test_reset_leaves_unrelated_clock_timers_intact() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        purge_closed_orders_interval_mins: Some(5),
        ..Default::default()
    };

    let mut engine = ExecutionEngine::new(clock.clone(), cache, Some(config));
    engine.start();
    assert!(
        clock
            .borrow()
            .timer_names()
            .contains(&"ExecEngine_PURGE_CLOSED_ORDERS"),
        "engine purge timer should be registered after start",
    );

    let callback: TimeEventCallback = TimeEventCallback::from(|_: TimeEvent| {});
    clock
        .borrow_mut()
        .set_timer_ns(
            "EXT_UNRELATED",
            DurationNanos::from_mins(1),
            None,
            None,
            Some(callback),
            None,
            None,
        )
        .unwrap();

    engine.reset();

    let clock_borrow = clock.borrow();
    let names = clock_borrow.timer_names();
    assert!(
        names.contains(&"EXT_UNRELATED"),
        "engine.reset must not cancel unrelated timers, names={names:?}",
    );
    assert!(
        !names.contains(&"ExecEngine_PURGE_CLOSED_ORDERS"),
        "engine.reset should cancel engine-owned purge timers, names={names:?}",
    );
}

#[rstest]
fn test_dispose_leaves_unrelated_clock_timers_intact() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        purge_closed_orders_interval_mins: Some(5),
        ..Default::default()
    };

    let mut engine = ExecutionEngine::new(clock.clone(), cache, Some(config));
    engine.start();

    let callback: TimeEventCallback = TimeEventCallback::from(|_: TimeEvent| {});
    clock
        .borrow_mut()
        .set_timer_ns(
            "EXT_UNRELATED",
            DurationNanos::from_mins(1),
            None,
            None,
            Some(callback),
            None,
            None,
        )
        .unwrap();

    engine.dispose();

    let clock_borrow = clock.borrow();
    let names = clock_borrow.timer_names();
    assert!(
        names.contains(&"EXT_UNRELATED"),
        "engine.dispose must not cancel unrelated timers, names={names:?}",
    );
    assert!(
        !names.contains(&"ExecEngine_PURGE_CLOSED_ORDERS"),
        "engine.dispose should cancel engine-owned purge timers, names={names:?}",
    );
}

/// Runs a NETTING open -> flip (buy 100k, then sell 150k on the reused position ID)
/// and returns the reused position's replay-log length and snapshot frame count.
fn run_netting_flip(execution_engine: &mut ExecutionEngine) -> (usize, usize) {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let position_id = PositionId::new(format!("{}-{strategy_id}", instrument.id));
    setup_netting_snapshot_engine(execution_engine, &instrument);

    process_filled_order(
        execution_engine,
        trader_id,
        strategy_id,
        &instrument,
        "O-REPLAY-FLIP-1",
        "V-REPLAY-FLIP-1",
        "T-REPLAY-FLIP-1",
        OrderSide::Buy,
        100_000,
        position_id,
    );
    process_filled_order(
        execution_engine,
        trader_id,
        strategy_id,
        &instrument,
        "O-REPLAY-FLIP-2",
        "V-REPLAY-FLIP-2",
        "T-REPLAY-FLIP-2",
        OrderSide::Sell,
        150_000,
        position_id,
    );

    let cache = execution_engine.cache().borrow();
    let position = cache
        .position(&position_id)
        .expect("flipped position should exist under the reused ID");
    assert!(
        cache.is_position_open(&position_id),
        "flipped position should be open"
    );
    assert_eq!(position.side, PositionSide::Short);
    assert_eq!(position.quantity, Quantity::from(50_000));

    (
        position.replay_events.len(),
        cache.position_snapshot_count(&position_id),
    )
}

#[rstest]
fn test_netting_flip_bounds_replay_events_by_default(mut execution_engine: ExecutionEngine) {
    let (replay_len, snapshot_count) = run_netting_flip(&mut execution_engine);

    // Only the current cycle's fill
    assert_eq!(replay_len, 1);
    assert_eq!(snapshot_count, 1);
}

#[rstest]
fn test_netting_flip_carries_replay_events_when_enabled() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        carry_replay_events_on_reopen: true,
        ..Default::default()
    };
    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let (replay_len, snapshot_count) = run_netting_flip(&mut execution_engine);

    // Prior cycle's entry and closing split fills, plus the current cycle's fill
    assert_eq!(replay_len, 3);
    assert_eq!(snapshot_count, 1);
}

const REOPEN_ENTRY_ORDER_ID: &str = "O-REPLAY-REOPEN-1";
const REOPEN_ENTRY_TRADE_ID: &str = "T-REPLAY-REOPEN-1";

/// Runs a NETTING open -> close -> reopen (buy 100k, sell 100k, buy 100k on the same
/// position ID) and returns the reused position ID.
fn run_netting_reopen(execution_engine: &mut ExecutionEngine) -> PositionId {
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let position_id = PositionId::new(format!("{}-{strategy_id}", instrument.id));
    setup_netting_snapshot_engine(execution_engine, &instrument);
    let prior_snapshots = execution_engine
        .cache()
        .borrow()
        .position_snapshot_count(&position_id);

    for (client_order_id, venue_order_id, trade_id, side) in [
        (
            REOPEN_ENTRY_ORDER_ID,
            "V-REPLAY-REOPEN-1",
            REOPEN_ENTRY_TRADE_ID,
            OrderSide::Buy,
        ),
        (
            "O-REPLAY-REOPEN-2",
            "V-REPLAY-REOPEN-2",
            "T-REPLAY-REOPEN-2",
            OrderSide::Sell,
        ),
        (
            "O-REPLAY-REOPEN-3",
            "V-REPLAY-REOPEN-3",
            "T-REPLAY-REOPEN-3",
            OrderSide::Buy,
        ),
    ] {
        process_filled_order(
            execution_engine,
            trader_id,
            strategy_id,
            &instrument,
            client_order_id,
            venue_order_id,
            trade_id,
            side,
            100_000,
            position_id,
        );
    }

    let cache = execution_engine.cache().borrow();
    let position = cache
        .position(&position_id)
        .expect("reopened position should exist under the reused ID");
    assert!(
        cache.is_position_open(&position_id),
        "reopened position should be open"
    );
    assert_eq!(position.side, PositionSide::Long);
    assert_eq!(position.quantity, Quantity::from(100_000));
    assert_eq!(
        cache.position_snapshot_count(&position_id),
        prior_snapshots + 1
    );

    position_id
}

/// Builds an `OrderFillVoided` from the cached `OrderFilled` for `trade_id`.
///
/// `Order::validate_fill_void` rejects a void whose venue order ID, account ID, side, type,
/// last price, currency, liquidity side, or position ID differs from the original fill, so
/// copying them from the fill is the only way to reach the position correction path.
fn build_fill_void_from_cached_fill(
    execution_engine: &ExecutionEngine,
    client_order_id: &str,
    trade_id: &str,
    voided_qty: Quantity,
) -> OrderEventAny {
    let cache = execution_engine.cache().borrow();
    let order = cache
        .order(&ClientOrderId::from(client_order_id))
        .expect("filled order should be cached");
    let trade_id = TradeId::new(trade_id);
    let fill = order
        .events()
        .into_iter()
        .find_map(|event| match event {
            OrderEventAny::Filled(fill) if fill.trade_id == trade_id => Some(fill.clone()),
            _ => None,
        })
        .expect("order should hold the fill being voided");

    OrderEventAny::FillVoided(
        OrderFillVoidedSpec::builder()
            .trader_id(fill.trader_id)
            .strategy_id(fill.strategy_id)
            .instrument_id(fill.instrument_id)
            .client_order_id(fill.client_order_id)
            .venue_order_id(fill.venue_order_id)
            .account_id(fill.account_id)
            .trade_id(fill.trade_id)
            .voided_qty(voided_qty)
            .order_side(fill.order_side)
            .order_type(fill.order_type)
            .last_px(fill.last_px)
            .currency(fill.currency)
            .liquidity_side(fill.liquidity_side)
            .maybe_position_id(fill.position_id)
            .build(),
    )
}

#[rstest]
fn test_closed_netting_position_ignores_duplicate_from_prior_cycle() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        carry_replay_events_on_reopen: true,
        ..Default::default()
    };
    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument = audusd_sim();
    let position_id = run_netting_reopen(&mut execution_engine);

    process_filled_order(
        &mut execution_engine,
        trader_id,
        strategy_id,
        &instrument,
        "O-REPLAY-CLOSE-4",
        "V-REPLAY-CLOSE-4",
        "T-REPLAY-CLOSE-4",
        OrderSide::Sell,
        100_000,
        position_id,
    );
    process_filled_order(
        &mut execution_engine,
        trader_id,
        strategy_id,
        &instrument,
        "O-REPLAY-DUPLICATE",
        "V-REPLAY-DUPLICATE",
        REOPEN_ENTRY_TRADE_ID,
        OrderSide::Buy,
        100_000,
        position_id,
    );

    {
        let cache = execution_engine.cache().borrow();
        let position = cache.position(&position_id).unwrap();

        assert!(position.is_closed());
        assert_eq!(position.quantity, Quantity::from(0));
        assert_eq!(position.replay_events.len(), 4);
        assert_eq!(cache.position_snapshot_count(&position_id), 1);
    }

    let voided = build_fill_void_from_cached_fill(
        &execution_engine,
        "O-REPLAY-CLOSE-4",
        "T-REPLAY-CLOSE-4",
        Quantity::from(100_000),
    );
    execution_engine.process(&voided);

    let cache = execution_engine.cache().borrow();
    let position = cache.position(&position_id).unwrap();

    assert_eq!(position.side, PositionSide::Long);
    assert_eq!(position.quantity, Quantity::from(100_000));
    assert_eq!(
        position.opening_order_id,
        ClientOrderId::from("O-REPLAY-REOPEN-3"),
    );
    assert_eq!(position.events.len(), 1);
    assert_eq!(position.replay_events.len(), 4);
    assert_eq!(position.fill_voids.len(), 1);
    assert_eq!(position.trade_ids.len(), 1);
    assert!(
        position
            .trade_ids
            .contains(&TradeId::from("T-REPLAY-REOPEN-3")),
    );
}

#[rstest]
fn test_netting_reopen_leaves_snapshot_unencoded_without_anchorer(
    mut execution_engine: ExecutionEngine,
) {
    let position_id = run_netting_reopen(&mut execution_engine);
    let blob_ref = format!("cache://position-snapshots/{}/0", position_id.as_str());

    let cache = execution_engine.cache().borrow();

    // With no anchorer installed nothing needs the encoded frame, and
    // `snapshot_position_encoded` is the only path that stores a generic entry.
    assert_eq!(cache.get(&blob_ref).unwrap(), None);
    assert_eq!(cache.position_snapshot_count(&position_id), 1);
    assert_eq!(cache.position_snapshots(Some(&position_id), None).len(), 1);
}

#[rstest]
fn test_flip_fill_void_reaching_the_closing_fragment_settles_snapshots() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        carry_replay_events_on_reopen: true,
        ..Default::default()
    };
    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    let (_, snapshot_count) = run_netting_flip(&mut execution_engine);
    let position_id = PositionId::new(format!(
        "{}-{}",
        audusd_sim().id,
        StrategyId::test_default()
    ));

    // The flip split the 150,000 sell into a 100,000 closing fragment and a 50,000 reopening
    // fragment under one trade ID. Voiding 120,000 reaches past the reopening fragment into the
    // archived cycle, so presence of that trade in the current cycle does not mean the
    // correction stays inside it.
    let voided = build_fill_void_from_cached_fill(
        &execution_engine,
        "O-REPLAY-FLIP-2",
        "T-REPLAY-FLIP-2",
        Quantity::from(120_000),
    );

    execution_engine.process(&voided);

    let cache = execution_engine.cache().borrow();
    let position = cache.position(&position_id).unwrap();

    assert_eq!(snapshot_count, 1);
    // Corrected history is buy 100,000 then sell 30,000, which never goes flat, so the archived
    // cycle it reshaped is settled away entirely
    assert_eq!(cache.position_snapshot_count(&position_id), 0);
    assert_eq!(position.side, PositionSide::Long);
    assert_eq!(position.quantity, Quantity::from(70_000));
}

#[rstest]
fn test_successive_flip_fill_voids_within_the_reopening_fragment_keep_snapshots() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        carry_replay_events_on_reopen: true,
        ..Default::default()
    };
    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));

    // One archived cycle from the reopen, then a flip archives a second
    let position_id = run_netting_reopen(&mut execution_engine);
    process_filled_order(
        &mut execution_engine,
        TraderId::test_default(),
        StrategyId::test_default(),
        &audusd_sim(),
        "O-FLIP-VOID",
        "V-FLIP-VOID",
        "T-FLIP-VOID",
        OrderSide::Sell,
        150_000,
        position_id,
    );
    assert_eq!(
        execution_engine
            .cache()
            .borrow()
            .position_snapshot_count(&position_id),
        2,
    );

    // `voided_qty` is cumulative while each correction shrinks the fragment recorded on the
    // position, so both of these stay inside the original 50,000 reopening fragment. Settling
    // on either would collapse the two archived cycles into one.
    for cumulative_qty in [20_000, 40_000] {
        let voided = build_fill_void_from_cached_fill(
            &execution_engine,
            "O-FLIP-VOID",
            "T-FLIP-VOID",
            Quantity::from(cumulative_qty),
        );
        execution_engine.process(&voided);

        let cache = execution_engine.cache().borrow();
        assert_eq!(
            cache.position_snapshot_count(&position_id),
            2,
            "cumulative void of {cumulative_qty} moved no cycle boundary"
        );
    }

    let cache = execution_engine.cache().borrow();
    let position = cache.position(&position_id).unwrap();

    // Buy 100,000 then sell 110,000 leaves the flip intact, 10,000 short
    assert_eq!(position.side, PositionSide::Short);
    assert_eq!(position.quantity, Quantity::from(10_000));
}

#[rstest]
fn test_prior_cycle_fill_void_rejected_without_carried_replay(
    mut execution_engine: ExecutionEngine,
) {
    let position_id = run_netting_reopen(&mut execution_engine);
    let voided = build_fill_void_from_cached_fill(
        &execution_engine,
        REOPEN_ENTRY_ORDER_ID,
        REOPEN_ENTRY_TRADE_ID,
        Quantity::from(40_000),
    );

    execution_engine.process(&voided);

    let cache = execution_engine.cache().borrow();
    let order = cache
        .order(&ClientOrderId::from(REOPEN_ENTRY_ORDER_ID))
        .unwrap();
    let position = cache.position(&position_id).unwrap();

    // The prior cycle's fill is no longer in the replay log, so the correction cannot be
    // allocated and the engine leaves both the order and the position untouched.
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), Quantity::from(100_000));
    assert_eq!(order.voided_qty(), Quantity::from(0));
    assert!(position.fill_voids.is_empty());
    assert_eq!(position.quantity, Quantity::from(100_000));
    assert_eq!(position.replay_events.len(), 1);
    // No correction applied, so the archived cycle stays in the snapshot history
    assert_eq!(cache.position_snapshot_count(&position_id), 1);
}

#[rstest]
fn test_fill_void_reopening_archived_cycle_removes_only_its_snapshot() {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let config = ExecutionEngineConfig {
        carry_replay_events_on_reopen: true,
        ..Default::default()
    };
    let mut execution_engine = ExecutionEngine::new(clock, cache, Some(config));
    let position_id = run_netting_reopen(&mut execution_engine);
    process_filled_order(
        &mut execution_engine,
        TraderId::test_default(),
        StrategyId::test_default(),
        &audusd_sim(),
        "O-ARCHIVED-CLOSE",
        "V-ARCHIVED-CLOSE",
        "T-ARCHIVED-CLOSE",
        OrderSide::Sell,
        100_000,
        position_id,
    );
    let voided = build_fill_void_from_cached_fill(
        &execution_engine,
        "O-ARCHIVED-CLOSE",
        "T-ARCHIVED-CLOSE",
        Quantity::from(100_000),
    );

    // An interrupted reopen leaves the closed cycle both archived and cached
    let archived = {
        let mut cache = execution_engine.cache().borrow_mut();
        let closed = cache.position_owned(&position_id).unwrap();
        cache.snapshot_position(&closed).unwrap();
        cache.position_snapshot_bytes(&position_id).unwrap()
    };

    execution_engine.process(&voided);

    let cache = execution_engine.cache().borrow();
    let position = cache.position(&position_id).unwrap();
    assert_eq!(archived.len(), 2);
    assert_eq!(position.side, PositionSide::Long);
    assert_eq!(position.quantity, Quantity::from(100_000));
    assert_eq!(
        cache.position_snapshot_bytes(&position_id),
        Some(archived[..1].to_vec())
    );
}

#[rstest]
fn test_prior_cycle_fill_void_applied_with_carried_replay(
    #[values(false, true)] restore_earlier_cycle: bool,
) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let config = ExecutionEngineConfig {
        carry_replay_events_on_reopen: true,
        ..Default::default()
    };

    let mut execution_engine = ExecutionEngine::new(clock.clone(), cache, Some(config));

    if restore_earlier_cycle {
        let earlier_cache = Rc::new(RefCell::new(Cache::default()));
        let mut earlier_engine = ExecutionEngine::new(clock, Rc::clone(&earlier_cache), None);
        let position_id = run_netting_reopen(&mut earlier_engine);
        let blob_ref = format!("{}{position_id}/0", CacheSnapshotRef::POSITION_PREFIX);
        let blob = earlier_cache
            .borrow_mut()
            .load_snapshot_blob(&blob_ref)
            .unwrap()
            .unwrap();
        execution_engine
            .cache()
            .borrow_mut()
            .restore_snapshot_blob(&blob_ref, blob)
            .unwrap();
    }

    let position_id = run_netting_reopen(&mut execution_engine);
    let archived = execution_engine
        .cache()
        .borrow()
        .position_snapshot_bytes(&position_id)
        .unwrap();
    let voided = build_fill_void_from_cached_fill(
        &execution_engine,
        REOPEN_ENTRY_ORDER_ID,
        REOPEN_ENTRY_TRADE_ID,
        Quantity::from(40_000),
    );

    execution_engine.process(&voided);

    let cache = execution_engine.cache().borrow();
    let order = cache
        .order(&ClientOrderId::from(REOPEN_ENTRY_ORDER_ID))
        .unwrap();
    let position = cache.position(&position_id).unwrap();

    // The carried replay log still holds the prior cycle's fill, so the correction applies
    // and the whole log replays: buy 60k, sell 100k, buy 100k leaves 60k long.
    assert_eq!(order.status(), OrderStatus::Voided);
    assert_eq!(order.filled_qty(), Quantity::from(60_000));
    assert_eq!(order.voided_qty(), Quantity::from(40_000));
    assert_eq!(position.fill_voids.len(), 1);
    assert_eq!(position.side, PositionSide::Long);
    assert_eq!(position.quantity, Quantity::from(60_000));
    assert_eq!(position.replay_events.len(), 3);
    // The rebuild spans both logged cycles, so only a cycle from before the log stays archived
    assert_eq!(archived.len(), 1 + usize::from(restore_earlier_cycle));
    assert_eq!(
        cache.position_snapshot_bytes(&position_id),
        restore_earlier_cycle.then(|| archived[..1].to_vec())
    );
}

#[rstest]
#[case::report(false)]
#[case::event(true)]
fn test_zero_quantity_fill_preserves_order_and_trade_id(
    mut execution_engine: ExecutionEngine,
    #[case] direct_event: bool,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let trade_id = TradeId::from("T-ZERO-RETRY");
    let before = execution_engine
        .cache()
        .borrow()
        .order(&client_order_id)
        .unwrap()
        .clone();
    let mut report = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        VenueOrderId::from("V-001"),
        trade_id,
        Quantity::zero(0),
        Price::from("1.00000"),
    );
    report.commission = Money::from("123.45 USD");

    if direct_event {
        let mut fill = build_order_filled(
            order.trader_id(),
            order.strategy_id(),
            instrument.id(),
            client_order_id,
            report.venue_order_id,
            report.account_id,
            trade_id,
            order.order_side(),
            order.order_type(),
            report.last_qty,
            report.last_px,
            instrument.quote_currency(),
            report.liquidity_side,
            None,
            None,
        );
        fill.commission = Some(report.commission);
        execution_engine.process(&OrderEventAny::Filled(fill));
    } else {
        execution_engine.reconcile_fill_report(&report);
    }

    {
        let cache = execution_engine.cache().borrow();
        assert_eq!(*cache.order(&client_order_id).unwrap(), before);
        assert_eq!(cache.positions_total_count(None, None, None, None, None), 0);
    }

    report.last_qty = Quantity::from(50_000);
    report.commission = Money::from("0.10 USD");
    execution_engine.reconcile_fill_report(&report);

    let cache = execution_engine.cache().borrow();
    let updated = cache.order(&client_order_id).unwrap();
    assert_eq!(updated.filled_qty(), Quantity::from(50_000));
    assert_eq!(updated.trade_ids(), vec![&trade_id]);
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 1);
}

#[rstest]
fn test_zero_quantity_fill_does_not_create_external_order(mut execution_engine: ExecutionEngine) {
    let instrument = audusd_sim();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    let client_order_id = ClientOrderId::from("O-ZERO-EXTERNAL");
    let report = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        VenueOrderId::from("V-ZERO-EXTERNAL"),
        TradeId::from("T-ZERO-EXTERNAL"),
        Quantity::zero(0),
        Price::from("1.00000"),
    );

    execution_engine.reconcile_fill_report(&report);

    let cache = execution_engine.cache().borrow();
    assert!(!cache.order_exists(&client_order_id));
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 0);
}

#[rstest]
#[case::stale(1_000_000, false)]
#[case::newer(3_000_000, true)]
fn test_reconciliation_preserves_amendment_for_authoritative_client(
    mut execution_engine: ExecutionEngine,
    #[values("runtime", "bundle")] path: &str,
    #[case] report_ts: u64,
    #[case] expected_update: bool,
) {
    execution_engine
        .register_client(Box::new(LifecycleExecutionClient {
            client_id: ClientId::from("STUB"),
            error_message: None,
            calls: Rc::new(RefCell::new(Vec::new())),
            connected: true,
            requires_authoritative_fills: true,
        }))
        .unwrap();

    let (instrument, order) = prepare_initialized_order_with_account(
        &execution_engine,
        CashAccount::default().into(),
        OrderType::Limit,
    );
    execution_engine.process(&TestOrderEventStubs::submitted(
        &order,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from("V-001"),
    ));
    let order = cached_order_or(&execution_engine, &order);
    let amended_price = Price::from("1.00100");
    let updated = OrderUpdatedSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(order.instrument_id())
        .client_order_id(order.client_order_id())
        .quantity(order.quantity())
        .price(amended_price)
        .ts_event(UnixNanos::from(2_000_000))
        .ts_init(UnixNanos::from(2_000_000))
        .build();
    execution_engine.process(&OrderEventAny::Updated(updated));
    let mut report = create_order_status_report(
        Some(order.client_order_id()),
        order.venue_order_id().unwrap(),
        instrument.id(),
        OrderStatus::Accepted,
        order.quantity(),
        Quantity::from(0),
    );
    report.price = Some(Price::from("1.00200"));
    report.ts_last = UnixNanos::from(report_ts);
    match path {
        "runtime" => execution_engine.reconcile_order_status_report(&report),
        "bundle" => {
            let fill = create_fill_report_with_account(
                report.account_id,
                instrument.id(),
                Some(order.client_order_id()),
                report.venue_order_id,
                TradeId::from("T-AMENDMENT"),
                Quantity::from(50_000),
                Price::from("1.00000"),
            );
            execution_engine.reconcile_order_with_fills(&report, &[fill]);
        }
        _ => unreachable!(),
    }

    let cached = execution_engine
        .cache()
        .borrow()
        .order(&order.client_order_id())
        .unwrap()
        .clone();

    let expected_price = if expected_update {
        Price::from("1.00200")
    } else {
        amended_price
    };

    assert_eq!(cached.price(), Some(expected_price));
    assert_eq!(
        cached.filled_qty(),
        Quantity::from(if path == "bundle" { 50_000 } else { 0 }),
    );
}

#[rstest]
fn test_reconciliation_requires_authoritative_fills(
    mut execution_engine: ExecutionEngine,
    #[values("runtime", "snapshot", "bundle")] path: &str,
    #[values(None, Some(false), Some(true))] cached_origin: Option<bool>,
    #[values(false, true)] requires_authoritative_fills: bool,
) {
    let client_id = ClientId::from("SYN");
    let account_id = AccountId::from("SYN-001");
    execution_engine
        .register_client(Box::new(LifecycleExecutionClient {
            client_id,
            error_message: None,
            calls: Rc::new(RefCell::new(Vec::new())),
            connected: true,
            requires_authoritative_fills,
        }))
        .unwrap();

    execution_engine
        .register_client(Box::new(LifecycleExecutionClient {
            client_id: ClientId::from("SECOND"),
            error_message: None,
            calls: Rc::new(RefCell::new(Vec::new())),
            connected: true,
            requires_authoritative_fills: false,
        }))
        .unwrap();

    let mut instrument = audusd_sim();
    instrument.id = InstrumentId::from("AUD/USD.SYN");
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();
    let client_order_id = ClientOrderId::from("O-REAL-FILLS");
    let venue_order_id = VenueOrderId::from("V-REAL-FILLS");
    let mut report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    );
    report.account_id = account_id;

    if let Some(cached_origin) = cached_origin {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100_000))
            .price(Price::from("1.00000"))
            .build();
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();
        execution_engine
            .cache()
            .borrow_mut()
            .add_order(order, None, cached_origin.then_some(client_id), false)
            .unwrap();
    }

    match path {
        "runtime" => execution_engine.reconcile_order_status_report(&report),
        "snapshot" => {
            let mut mass = ExecutionMassStatus::new(
                client_id,
                account_id,
                Venue::from("SYN"),
                UnixNanos::from(2_000_000),
                None,
            );
            mass.add_order_reports(vec![report]);
            execution_engine.reconcile_execution_mass_status(&mass);
        }
        "bundle" => {
            let fill = create_fill_report_with_account(
                account_id,
                instrument.id(),
                Some(client_order_id),
                venue_order_id,
                TradeId::from("T-REAL"),
                Quantity::from(70_000),
                Price::from("1.00000"),
            );
            execution_engine.reconcile_order_with_fills(&report, &[fill]);
        }
        _ => unreachable!(),
    }

    let cache = execution_engine.cache().borrow();

    let order = cache.order(&client_order_id).unwrap();

    let expected_quantity = if requires_authoritative_fills {
        if path == "bundle" { 70_000 } else { 0 }
    } else {
        100_000
    };

    assert_eq!(order.filled_qty(), Quantity::from(expected_quantity));
    assert_eq!(
        order.status(),
        if requires_authoritative_fills {
            if path == "bundle" {
                OrderStatus::PartiallyFilled
            } else {
                OrderStatus::Accepted
            }
        } else {
            OrderStatus::Filled
        }
    );

    if requires_authoritative_fills {
        let expected_ids = if path == "bundle" {
            vec![TradeId::from("T-REAL")]
        } else {
            vec![]
        };

        assert_eq!(order.trade_ids(), expected_ids.iter().collect::<Vec<_>>());

        if path == "bundle" {
            assert_eq!(
                order.commissions().get(&Currency::USD()),
                Some(&Money::from("0.10 USD"))
            );
        }
    }
}

#[rstest]
fn test_reconciliation_initialized_order_requires_authoritative_fills(
    mut execution_engine: ExecutionEngine,
) {
    let client_id = ClientId::from("SYN");
    let account_id = AccountId::from("SYN-001");
    execution_engine
        .register_client(Box::new(LifecycleExecutionClient {
            client_id,
            error_message: None,
            calls: Rc::new(RefCell::new(Vec::new())),
            connected: true,
            requires_authoritative_fills: true,
        }))
        .unwrap();

    let mut instrument = audusd_sim();
    instrument.id = InstrumentId::from("AUD/USD.SYN");
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .unwrap();

    let client_order_id = ClientOrderId::from("O-INIT-AUTH-FILLS");
    let venue_order_id = VenueOrderId::from("V-INIT-AUTH-FILLS");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order, None, Some(client_id), false)
        .unwrap();

    let mut report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    );
    report.account_id = account_id;

    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.status(), OrderStatus::Accepted);
    assert_eq!(order.account_id(), Some(account_id));
    assert_eq!(order.venue_order_id(), Some(venue_order_id));
    assert_eq!(order.filled_qty(), Quantity::from(0));
}

#[rstest]
fn test_authoritative_external_partial_status_keeps_order_quantity(
    mut execution_engine: ExecutionEngine,
    #[values(false, true)] instrument_available: bool,
) {
    let client_id = ClientId::from("SYN");
    let account_id = AccountId::from("SYN-001");
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(cash_account_for(account_id).into())
        .unwrap();
    execution_engine
        .register_client(Box::new(LifecycleExecutionClient {
            client_id,
            error_message: None,
            calls: Rc::new(RefCell::new(Vec::new())),
            connected: true,
            requires_authoritative_fills: true,
        }))
        .unwrap();

    let mut instrument = audusd_sim();
    instrument.id = InstrumentId::from("AUD/USD.SYN");

    if instrument_available {
        execution_engine
            .cache()
            .borrow_mut()
            .add_instrument(instrument.clone().into())
            .unwrap();
    }

    let client_order_id = ClientOrderId::from("O-EXTERNAL-REAL");
    let venue_order_id = VenueOrderId::from("V-EXTERNAL-REAL");
    let mut report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::PartiallyFilled,
        Quantity::from(100_000),
        Quantity::from(40_000),
    );
    report.account_id = account_id;
    execution_engine.reconcile_order_status_report(&report);
    if !instrument_available {
        let cache = execution_engine.cache().borrow();
        assert!(!cache.order_exists(&client_order_id));
        assert_eq!(cache.positions_total_count(None, None, None, None, None), 0);
        return;
    }

    {
        let cache = execution_engine.cache().borrow();
        let order = cache.order(&client_order_id).unwrap();
        assert_eq!(order.quantity(), Quantity::from(100_000));
        assert_eq!(order.filled_qty(), Quantity::zero(0));
        assert_eq!(order.status(), OrderStatus::Accepted);
    }

    for (trade_id, quantity) in [("T-FIRST", 40_000), ("T-SECOND", 60_000)] {
        let fill = create_fill_report_with_account(
            account_id,
            instrument.id(),
            Some(client_order_id),
            venue_order_id,
            TradeId::from(trade_id),
            Quantity::from(quantity),
            Price::from("1.00000"),
        );
        execution_engine.reconcile_fill_report(&fill);
        execution_engine.reconcile_fill_report(&fill);
    }

    let cache = execution_engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.quantity(), Quantity::from(100_000));
    assert_eq!(order.filled_qty(), Quantity::from(100_000));
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(
        order.trade_ids(),
        vec![&TradeId::from("T-FIRST"), &TradeId::from("T-SECOND")]
    );
    assert_eq!(
        order.commissions().get(&Currency::USD()),
        Some(&Money::from("0.20 USD"))
    );
    let positions = cache.positions_open(None, None, None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].quantity, Quantity::from(100_000));
}

struct LifecycleExecutionClient {
    requires_authoritative_fills: bool,
    client_id: ClientId,
    error_message: Option<&'static str>,
    calls: Rc<RefCell<Vec<(ClientId, &'static str)>>>,
    connected: bool,
}

impl LifecycleExecutionClient {
    fn record(&self, operation: &'static str) -> anyhow::Result<()> {
        self.calls.borrow_mut().push((self.client_id, operation));

        if let Some(error_message) = self.error_message {
            anyhow::bail!("{error_message}");
        }

        Ok(())
    }
}

#[async_trait::async_trait(?Send)]
impl ExecutionClient for LifecycleExecutionClient {
    fn requires_authoritative_fills(&self) -> bool {
        self.requires_authoritative_fills
    }

    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn account_id(&self) -> AccountId {
        AccountId::from("SYN-001")
    }

    fn venue(&self) -> Venue {
        Venue::from("SYN")
    }

    fn oms_type(&self) -> OmsType {
        OmsType::Netting
    }

    fn get_account(&self) -> Option<AccountAny> {
        None
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    fn generate_account_state(
        &self,
        _: Vec<AccountBalance>,
        _: Vec<MarginBalance>,
        _: bool,
        _: UnixNanos,
        _: Option<Params>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn modify_order(&self, _: ModifyOrder) -> anyhow::Result<()> {
        self.record("modify")
    }

    fn batch_modify_orders(&self, _: BatchModifyOrders) -> anyhow::Result<()> {
        self.record("batch_modify")
    }

    fn cancel_order(&self, _: CancelOrder) -> anyhow::Result<()> {
        self.record("cancel")
    }

    fn cancel_all_orders(&self, _: CancelAllOrders) -> anyhow::Result<()> {
        self.record("cancel_all")
    }

    fn batch_cancel_orders(&self, _: BatchCancelOrders) -> anyhow::Result<()> {
        self.record("batch_cancel")
    }

    fn query_order(&self, _: QueryOrder) -> anyhow::Result<()> {
        self.record("query_order")
    }

    fn query_account(&self, _: QueryAccount) -> anyhow::Result<()> {
        self.record("query")
    }

    fn start(&mut self) -> anyhow::Result<()> {
        self.record("start")
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.record("stop")
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        self.record("reset")
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        self.record("dispose")
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        self.record("connect")
            .map_err(|e| e.context("provider context"))?;
        self.connected = true;
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.record("disconnect")?;
        self.connected = false;
        Ok(())
    }
}

#[rstest]
#[case(Some("password=SYN-password bearer=SYN-token"))]
#[case(Some("https://SYN-user:SYN-password@example.invalid/SYN-path?token=SYN-token"))]
#[case(None)]
fn test_execution_client_lifecycle_logging(
    mut execution_engine: ExecutionEngine,
    #[case] error_message: Option<&'static str>,
) {
    capture_reconciliation_logs();
    let calls = Rc::new(RefCell::new(Vec::new()));

    for (client_id, error) in [
        (ClientId::from("FIRST"), error_message),
        (ClientId::from("SECOND"), None),
    ] {
        execution_engine
            .register_client(Box::new(LifecycleExecutionClient {
                requires_authoritative_fills: false,
                client_id,
                error_message: error,
                calls: Rc::clone(&calls),
                connected: false,
            }))
            .unwrap();
    }

    take_reconciliation_logs();
    let result = poll_to_completion(execution_engine.connect());

    if error_message.is_some() {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Failed to connect execution clients: FIRST"
        );
    } else {
        result.unwrap();
    }

    let expected = if error_message.is_some() {
        vec![(
            Level::Error,
            "Failed to connect execution client FIRST: connection failed".to_string(),
        )]
    } else {
        vec![]
    };

    assert_eq!(take_reconciliation_logs(), expected);
    assert_eq!(execution_engine.check_connected(), error_message.is_none());

    for (operation, action) in [
        ("start", ExecutionEngine::start as fn(&mut ExecutionEngine)),
        ("stop", ExecutionEngine::stop),
        ("stop", ExecutionEngine::stop_clients),
        ("reset", ExecutionEngine::reset),
        ("dispose", ExecutionEngine::dispose),
    ] {
        action(&mut execution_engine);

        let expected = if error_message.is_some() {
            vec![(
                Level::Error,
                format!("Failed to {operation} execution client FIRST"),
            )]
        } else {
            vec![]
        };

        assert_eq!(take_reconciliation_logs(), expected);
    }

    let result = poll_to_completion(execution_engine.disconnect());

    if error_message.is_some() {
        assert_eq!(
            result.unwrap_err().to_string(),
            "Failed to disconnect execution clients: FIRST"
        );
    } else {
        result.unwrap();
    }

    let expected_calls: Vec<_> = [
        "connect",
        "start",
        "stop",
        "stop",
        "reset",
        "dispose",
        "disconnect",
    ]
    .into_iter()
    .flat_map(|op| {
        [
            (ClientId::from("FIRST"), op),
            (ClientId::from("SECOND"), op),
        ]
    })
    .collect();

    assert_eq!(*calls.borrow(), expected_calls);
    assert_eq!(take_reconciliation_logs(), vec![]);
    assert!(
        !execution_engine
            .get_clients_mut()
            .iter()
            .find(|c| c.client_id() == ClientId::from("SECOND"))
            .unwrap()
            .is_connected()
    );
}

#[rstest]
fn test_connect_reports_all_failed_clients_without_provider_errors(
    mut execution_engine: ExecutionEngine,
) {
    capture_reconciliation_logs();
    let calls = Rc::new(RefCell::new(Vec::new()));

    for (client_id, error_message) in [
        ("SECOND", Some("password=SYN-password")),
        ("HEALTHY", None),
        ("FIRST", Some("https://SYN-user:SYN-token@example.invalid")),
    ] {
        execution_engine
            .register_client(Box::new(LifecycleExecutionClient {
                requires_authoritative_fills: false,
                client_id: ClientId::from(client_id),
                error_message,
                calls: Rc::clone(&calls),
                connected: false,
            }))
            .unwrap();
    }

    take_reconciliation_logs();
    let e = poll_to_completion(execution_engine.connect()).unwrap_err();

    assert_eq!(
        e.to_string(),
        "Failed to connect execution clients: SECOND, FIRST"
    );
    assert_eq!(e.chain().count(), 1);
    assert_eq!(
        execution_engine.client_connection_failures(),
        [ClientId::from("SECOND"), ClientId::from("FIRST")]
    );
    assert_eq!(
        *calls.borrow(),
        vec![
            (ClientId::from("SECOND"), "connect"),
            (ClientId::from("HEALTHY"), "connect"),
            (ClientId::from("FIRST"), "connect"),
        ]
    );
    assert_eq!(
        take_reconciliation_logs(),
        vec![
            (
                Level::Error,
                "Failed to connect execution client SECOND: connection failed".into()
            ),
            (
                Level::Error,
                "Failed to connect execution client FIRST: connection failed".into()
            ),
        ]
    );
    assert!(
        execution_engine
            .get_client(&ClientId::from("HEALTHY"))
            .unwrap()
            .is_connected()
    );

    execution_engine
        .deregister_client(ClientId::from("SECOND"))
        .unwrap();
    execution_engine
        .deregister_client(ClientId::from("FIRST"))
        .unwrap();
    poll_to_completion(execution_engine.connect()).unwrap();

    assert!(execution_engine.client_connection_failures().is_empty());
}

#[rstest]
#[case(Some("password=SYN-password token=SYN-token"))]
#[case(None)]
fn test_execution_command_logging(
    mut execution_engine: ExecutionEngine,
    #[case] error_message: Option<&'static str>,
    #[values(
        "modify",
        "batch_modify",
        "cancel",
        "cancel_all",
        "batch_cancel",
        "query",
        "query_order"
    )]
    operation: &'static str,
) {
    capture_reconciliation_logs();
    let client_id = ClientId::from("QUERIES");
    let command_id = UUID4::new();
    let calls = Rc::new(RefCell::new(Vec::new()));
    execution_engine
        .register_client(Box::new(LifecycleExecutionClient {
            requires_authoritative_fills: false,
            client_id,
            error_message,
            calls: Rc::clone(&calls),
            connected: false,
        }))
        .unwrap();

    take_reconciliation_logs();
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let instrument_id = audusd_sim().id();
    let client_order_id = ClientOrderId::from("O-QUERY-001");
    let ts_init = UnixNanos::from(1);

    let modify = ModifyOrder::new(
        trader_id,
        Some(client_id),
        strategy_id,
        instrument_id,
        client_order_id,
        None,
        Some(Quantity::from("10")),
        Some(Price::from("1.25")),
        None,
        command_id,
        ts_init,
        None,
        None,
        None,
    );

    let cancel = CancelOrder::new(
        trader_id,
        Some(client_id),
        strategy_id,
        instrument_id,
        client_order_id,
        None,
        command_id,
        ts_init,
        None,
        None,
        None,
    );

    let (command, description, level) = match operation {
        "modify" => (
            TradingCommand::ModifyOrder(modify),
            "modifying order",
            Level::Error,
        ),
        "batch_modify" => (
            TradingCommand::ModifyOrders(BatchModifyOrders::new(
                trader_id,
                Some(client_id),
                strategy_id,
                instrument_id,
                vec![modify],
                command_id,
                ts_init,
                None,
                None,
                None,
            )),
            "batch modifying orders",
            Level::Error,
        ),
        "cancel" => (
            TradingCommand::CancelOrder(cancel),
            "canceling order",
            Level::Error,
        ),
        "cancel_all" => (
            TradingCommand::CancelAllOrders(CancelAllOrders::new(
                trader_id,
                Some(client_id),
                strategy_id,
                instrument_id,
                None,
                command_id,
                ts_init,
                None,
                None,
                None,
            )),
            "canceling all orders",
            Level::Error,
        ),
        "batch_cancel" => (
            TradingCommand::CancelOrders(BatchCancelOrders::new(
                trader_id,
                Some(client_id),
                strategy_id,
                instrument_id,
                vec![cancel],
                command_id,
                ts_init,
                None,
                None,
                None,
            )),
            "batch canceling orders",
            Level::Error,
        ),
        "query" => (
            TradingCommand::QueryAccount(QueryAccount::new(
                trader_id,
                Some(client_id),
                AccountId::from("SYN-001"),
                command_id,
                ts_init,
                None,
                None,
                None,
            )),
            "querying account",
            Level::Warn,
        ),
        "query_order" => (
            TradingCommand::QueryOrder(QueryOrder::new(
                trader_id,
                Some(client_id),
                strategy_id,
                instrument_id,
                client_order_id,
                None,
                command_id,
                ts_init,
                None,
                None,
                None,
            )),
            "querying order",
            Level::Warn,
        ),
        _ => unreachable!(),
    };

    execution_engine.execute(command);

    let expected = if error_message.is_some() {
        vec![(
            level,
            format!("Error {description}: client QUERIES, command {command_id}"),
        )]
    } else {
        vec![]
    };

    assert_eq!(take_reconciliation_logs(), expected);
    assert_eq!(*calls.borrow(), vec![(client_id, operation)]);
}

fn amendment_pending_update(
    order: &OrderAny,
    command_id: UUID4,
    quantity: Option<u32>,
) -> OrderEventAny {
    OrderEventAny::PendingUpdate(
        OrderPendingUpdateSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .account_id(order.account_id().unwrap())
            .maybe_venue_order_id(order.venue_order_id())
            .causation_id(command_id)
            .maybe_quantity(quantity.map(Quantity::from))
            .build(),
    )
}

fn amendment_fill(
    order: &OrderAny,
    instrument: &InstrumentAny,
    trade_id: &str,
    qty: u32,
) -> OrderEventAny {
    OrderEventAny::Filled(build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        order.client_order_id(),
        order.venue_order_id().unwrap(),
        order.account_id().unwrap(),
        TradeId::new(trade_id),
        order.order_side(),
        order.order_type(),
        Quantity::from(qty),
        Price::from("1.00000"),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        Some(Money::from("2 USD")),
    ))
}

fn amendment_updated(order: &OrderAny, command_id: UUID4, qty: u32) -> OrderEventAny {
    let mut updated = build_order_updated(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Quantity::from(qty),
        order.venue_order_id(),
        order.account_id(),
        None,
        None,
        None,
        false,
    );
    updated.causation_id = Some(command_id);
    OrderEventAny::Updated(updated)
}

#[rstest]
#[case::split_across_ack(100_000, 100_000, false)]
#[case::crossing_old_qty(125_000, 75_000, false)]
#[case::both_before_ack(100_000, 100_000, true)]
fn test_amendment_fill_before_upsize_update_keeps_all_fills_and_position(
    #[case] first_fill_qty: u32,
    #[case] second_fill_qty: u32,
    #[case] both_before_ack: bool,
) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut execution_engine = ExecutionEngine::new(
        clock,
        cache,
        Some(ExecutionEngineConfig {
            manage_own_order_books: true,
            ..Default::default()
        }),
    );

    let instrument = InstrumentAny::CurrencyPair(audusd_sim());

    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );

    execution_engine
        .register_client(Box::new(stub_client))
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .trader_id(TraderId::test_default())
        .strategy_id(StrategyId::test_default())
        .instrument_id(instrument.id())
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    let command_id = UUID4::new();
    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .unwrap();
    execution_engine.process(&TestOrderEventStubs::submitted(
        &order,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from("V-UPSIZE"),
    ));

    let order = cached_order_or(&execution_engine, &order);
    execution_engine.process(&amendment_pending_update(&order, command_id, Some(200_000)));
    let updated = amendment_updated(&order, command_id, 200_000);

    execution_engine.process(&amendment_fill(
        &order,
        &instrument,
        "T-UPSIZE-1",
        first_fill_qty,
    ));

    if both_before_ack {
        execution_engine.process(&amendment_fill(
            &order,
            &instrument,
            "T-UPSIZE-2",
            second_fill_qty,
        ));

        {
            let cache = execution_engine.cache().borrow();
            let own_book = cache.own_order_book(&instrument.id()).unwrap();
            assert!(
                own_book.bid_client_order_ids().is_empty(),
                "zero-size order must not be re-inserted into own book"
            );
        }

        execution_engine.process(&updated);
    } else {
        execution_engine.process(&updated);
        execution_engine.process(&amendment_fill(
            &order,
            &instrument,
            "T-UPSIZE-2",
            second_fill_qty,
        ));
    }

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    let position_qty: Vec<_> = cache
        .positions(None, None, None, None, None)
        .iter()
        .map(|p| p.quantity)
        .collect();

    assert_eq!(cached_order.status(), OrderStatus::Filled);
    assert_eq!(cached_order.quantity(), Quantity::from(200_000));
    assert_eq!(cached_order.filled_qty(), Quantity::from(200_000));
    assert_eq!(cached_order.leaves_qty(), Quantity::zero(0));
    assert_eq!(cached_order.overfill_qty(), Quantity::zero(0));
    assert_eq!(position_qty, vec![Quantity::from(200_000)]);
}

#[rstest]
#[case::price_only_rejects_over_old_qty(None, 100_001)]
#[case::upsize_rejects_over_requested_qty(Some(200_000), 200_001)]
fn test_amendment_fill_overfill_guard_respects_pending_limit(
    mut execution_engine: ExecutionEngine,
    #[case] requested_qty: Option<u32>,
    #[case] excess_fill_qty: u32,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();

    execution_engine.process(&amendment_pending_update(
        &order,
        UUID4::new(),
        requested_qty,
    ));
    execution_engine.process(&amendment_fill(
        &order,
        &instrument,
        "T-EXCESS",
        excess_fill_qty,
    ));

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    assert_eq!(cached_order.filled_qty(), Quantity::zero(0));
    assert_eq!(cached_order.status(), OrderStatus::PendingUpdate);
    assert!(cache.positions(None, None, None, None, None).is_empty());
}

#[rstest]
fn test_amendment_fill_before_downsize_closes_order_and_matches_position(
    mut execution_engine: ExecutionEngine,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let command_id = UUID4::new();

    execution_engine.process(&amendment_pending_update(&order, command_id, Some(40_000)));
    execution_engine.process(&amendment_fill(&order, &instrument, "T-DOWN-1", 40_000));
    execution_engine.process(&amendment_updated(&order, command_id, 40_000));

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    let position_qty: Vec<_> = cache
        .positions(None, None, None, None, None)
        .iter()
        .map(|p| p.quantity)
        .collect();

    assert_eq!(cached_order.status(), OrderStatus::Filled);
    assert_eq!(cached_order.quantity(), Quantity::from(40_000));
    assert_eq!(cached_order.filled_qty(), Quantity::from(40_000));
    assert_eq!(cached_order.leaves_qty(), Quantity::zero(0));
    assert_eq!(position_qty, vec![Quantity::from(40_000)]);
}

#[rstest]
fn test_amendment_fill_reconciliation_ignores_stale_working_and_settles_terminal_filled(
    mut execution_engine: ExecutionEngine,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let venue_order_id = order.venue_order_id().unwrap();

    execution_engine.process(&amendment_pending_update(
        &order,
        UUID4::new(),
        Some(200_000),
    ));
    execution_engine.process(&amendment_fill(&order, &instrument, "T-EARLY-1", 100_000));

    // Stale working report at old quantity with drifted price must not close the pending upsize
    let mut stale_working = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::PartiallyFilled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    );
    stale_working.order_type = order.order_type();
    stale_working.price = Some(Price::from("1.00050"));
    execution_engine.reconcile_order_status_report(&stale_working);

    assert_eq!(
        cached_order_or(&execution_engine, &order).status(),
        OrderStatus::PendingUpdate
    );

    // Terminal Filled report at old quantity settles a lost ModifyRejected
    let mut terminal_filled = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::Filled,
        Quantity::from(100_000),
        Quantity::from(100_000),
    );
    terminal_filled.order_type = order.order_type();
    execution_engine.reconcile_order_status_report(&terminal_filled);

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    assert_eq!(cached_order.status(), OrderStatus::Filled);
    assert_eq!(cached_order.quantity(), Quantity::from(100_000));
    assert_eq!(cached_order.filled_qty(), Quantity::from(100_000));
    assert_eq!(cached_order.leaves_qty(), Quantity::zero(0));
}

#[rstest]
fn test_amendment_fill_pending_cancel_with_upsize_applies_working_quantity_before_fill(
    mut execution_engine: ExecutionEngine,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let venue_order_id = order.venue_order_id().unwrap();
    let account_id = order.account_id().unwrap();

    execution_engine.process(&amendment_pending_update(
        &order,
        UUID4::new(),
        Some(200_000),
    ));

    let mut pending_cancel = build_order_pending_cancel(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        client_order_id,
        account_id,
        Some(venue_order_id),
    );
    pending_cancel.causation_id = Some(UUID4::new());
    execution_engine.process(&OrderEventAny::PendingCancel(pending_cancel));

    let mut report = create_order_status_report(
        Some(client_order_id),
        venue_order_id,
        instrument.id(),
        OrderStatus::PartiallyFilled,
        Quantity::from(200_000),
        Quantity::from(125_000),
    );
    report.order_type = order.order_type();
    report.price = Some(Price::from("1.00000"));
    execution_engine.reconcile_order_status_report(&report);

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    assert_eq!(cached_order.status(), OrderStatus::PendingCancel);
    assert_eq!(cached_order.quantity(), Quantity::from(200_000));
    assert_eq!(cached_order.filled_qty(), Quantity::from(125_000));
    assert_eq!(cached_order.leaves_qty(), Quantity::from(75_000));
    assert_eq!(cached_order.overfill_qty(), Quantity::zero(0));
}

#[rstest]
fn test_amendment_fill_report_reconciliation_does_not_synthetically_raise_pending_upsize(
    mut execution_engine: ExecutionEngine,
) {
    let (instrument, order) = prepare_accepted_order(&mut execution_engine);
    let client_order_id = order.client_order_id();
    let venue_order_id = order.venue_order_id().unwrap();
    let command_id = UUID4::new();

    execution_engine.process(&amendment_pending_update(&order, command_id, Some(200_000)));

    let fill_report = create_fill_report(
        instrument.id(),
        Some(client_order_id),
        venue_order_id,
        TradeId::from("T-RECON-UPSIZE-1"),
        Quantity::from(125_000),
        Price::from("1.00000"),
    );
    execution_engine.reconcile_fill_report(&fill_report);

    {
        let cache = execution_engine.cache().borrow();
        let cached_order = cache.order(&client_order_id).unwrap();
        assert_eq!(cached_order.status(), OrderStatus::PendingUpdate);
        assert_eq!(cached_order.quantity(), Quantity::from(100_000));
        assert_eq!(cached_order.filled_qty(), Quantity::from(125_000));
        assert_eq!(cached_order.overfill_qty(), Quantity::from(25_000));
        assert_eq!(cached_order.leaves_qty(), Quantity::zero(0));
    }

    execution_engine.process(&amendment_updated(&order, command_id, 200_000));

    let cache = execution_engine.cache().borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    assert_eq!(cached_order.status(), OrderStatus::PartiallyFilled);
    assert_eq!(cached_order.quantity(), Quantity::from(200_000));
    assert_eq!(cached_order.filled_qty(), Quantity::from(125_000));
    assert_eq!(cached_order.leaves_qty(), Quantity::from(75_000));
    assert_eq!(cached_order.overfill_qty(), Quantity::zero(0));
}

#[rstest]
#[case::fill_only(false, 20)]
#[case::bundled(true, 10)]
fn external_order_acceptance_uses_source_timestamp(
    #[case] bundled: bool,
    #[case] expected_ts: u64,
) {
    set_message_bus(Rc::new(RefCell::new(MessageBus::default())));
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let mut cache = Cache::default();
    cache.add_instrument(instrument.clone()).unwrap();
    cache.add_account(CashAccount::default().into()).unwrap();
    let mut clock = VirtualClock::new();
    clock.advance_time(UnixNanos::from(50), true);

    let mut engine = ExecutionEngine::new(
        Rc::new(RefCell::new(clock)),
        Rc::new(RefCell::new(cache)),
        None,
    );

    let client_order_id = ClientOrderId::from("O-EXTERNAL");

    let fill = FillReport::new(
        AccountId::from("SIM-001"),
        instrument.id(),
        VenueOrderId::from("V-EXTERNAL"),
        TradeId::from("T-EXTERNAL"),
        OrderSide::Buy,
        Quantity::from(1),
        Price::from("1.5"),
        Money::zero(instrument.quote_currency()),
        LiquiditySide::Taker,
        Some(client_order_id),
        None,
        UnixNanos::from(20),
        UnixNanos::from(30),
        None,
    );

    if bundled {
        let report = OrderStatusReport::new(
            fill.account_id,
            fill.instrument_id,
            fill.client_order_id,
            fill.venue_order_id,
            Some(fill.order_side),
            OrderType::Market,
            TimeInForce::Ioc,
            OrderStatus::Filled,
            fill.last_qty,
            fill.last_qty,
            UnixNanos::from(10),
            fill.ts_event,
            UnixNanos::from(40),
            None,
        );

        engine.reconcile_order_with_fills(&report, std::slice::from_ref(&fill));
    } else {
        engine.reconcile_fill_report(&fill);
    }

    let cache = engine.cache().borrow();
    let order = cache.order(&client_order_id).unwrap();

    let [
        OrderEventAny::Initialized(_),
        OrderEventAny::Accepted(accepted),
        OrderEventAny::Filled(_),
    ] = order.events_ref()
    else {
        panic!("Unexpected external order events: {:?}", order.events_ref());
    };

    assert_eq!(accepted.client_order_id, client_order_id);
    assert_eq!(accepted.venue_order_id, fill.venue_order_id);
    assert_eq!(accepted.account_id, fill.account_id);
    assert_eq!(accepted.instrument_id, fill.instrument_id);
    assert_eq!(accepted.strategy_id, StrategyId::external());
    assert_eq!(accepted.trader_id, get_message_bus().borrow().trader_id);
    assert_eq!(accepted.ts_event, UnixNanos::from(expected_ts));
    assert_eq!(accepted.ts_init, UnixNanos::from(50));
    assert!(accepted.reconciliation);
}

#[rstest]
#[case(OrderStatus::Canceled)]
#[case(OrderStatus::Rejected)]
#[case(OrderStatus::Expired)]
fn bundled_fills_exclude_external_price_placeholder(#[case] status: OrderStatus) {
    set_message_bus(Rc::new(RefCell::new(MessageBus::default())));
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    let mut engine = ExecutionEngine::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        None,
    );

    let report = OrderStatusReport::new(
        AccountId::from("SIM-001"),
        instrument.id(),
        Some(ClientOrderId::from("O-BUNDLED-PRICE-UNKNOWN")),
        VenueOrderId::from("V-BUNDLED-PRICE-UNKNOWN"),
        Some(OrderSide::Buy),
        OrderType::Limit,
        TimeInForce::Gtc,
        status,
        Quantity::from(10),
        Quantity::zero(0),
        UnixNanos::default(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    let fill = FillReport::new(
        report.account_id,
        instrument.id(),
        report.venue_order_id,
        TradeId::from("T-BUNDLED-PRICE-UNKNOWN"),
        OrderSide::Buy,
        Quantity::from(1),
        Price::from("1.5"),
        Money::zero(instrument.quote_currency()),
        LiquiditySide::Taker,
        report.client_order_id,
        None,
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    engine.reconcile_order_with_fills(&report, &[fill]);

    assert_eq!(cache.borrow().order(&report.client_order_id.unwrap()), None);
}

#[rstest]
fn declined_fill_and_void_publish_negative_acknowledgment() {
    let (mut engine, instrument, nacks) = nack_engine();
    let overfill = nack_order_fill(&instrument, "T-OVERFILL", Quantity::from(200));
    let valid = nack_order_fill(&instrument, "T-VALID", Quantity::from(50));
    let zero_void = nack_order_fill_void(&valid, Quantity::from(0));

    engine.process(&OrderEventAny::Filled(overfill.clone()));
    engine.process(&OrderEventAny::Filled(valid.clone()));
    // A declined reconciliation projection is not an enqueued client event, so no NACK
    engine.project_reconciliation_fill(&valid);
    engine.process(&OrderEventAny::FillVoided(zero_void.clone()));

    assert_eq!(
        *nacks.borrow(),
        vec![
            OrderEventAny::Filled(overfill),
            OrderEventAny::FillVoided(zero_void),
        ]
    );
}

#[derive(Clone, Copy, Debug)]
enum DeclineCase {
    ZeroQuantityFill,
    DuplicateFill,
    DuplicateVoid,
    UnknownOrderFill,
    UnknownOrderCancel,
}

#[rstest]
#[case::zero_quantity_fill(DeclineCase::ZeroQuantityFill)]
#[case::duplicate_fill(DeclineCase::DuplicateFill)]
#[case::duplicate_void(DeclineCase::DuplicateVoid)]
#[case::unknown_order_fill(DeclineCase::UnknownOrderFill)]
#[case::unknown_order_cancel(DeclineCase::UnknownOrderCancel)]
fn declined_order_event_negative_acknowledgment(#[case] case: DeclineCase) {
    let (mut engine, instrument, nacks) = nack_engine();
    let fill = nack_order_fill(&instrument, "T-CASE", Quantity::from(50));

    let (events, expected) = match case {
        DeclineCase::ZeroQuantityFill => {
            let zero =
                OrderEventAny::Filled(nack_order_fill(&instrument, "T-ZERO", Quantity::from(0)));
            (vec![zero.clone()], vec![zero])
        }
        DeclineCase::DuplicateFill => {
            let filled = OrderEventAny::Filled(fill);
            (vec![filled.clone(), filled.clone()], vec![filled])
        }
        DeclineCase::DuplicateVoid => {
            let voided = OrderEventAny::FillVoided(nack_order_fill_void(&fill, fill.last_qty));

            (
                vec![OrderEventAny::Filled(fill), voided.clone(), voided.clone()],
                vec![voided],
            )
        }
        DeclineCase::UnknownOrderFill => {
            let mut unknown = fill;
            unknown.client_order_id = ClientOrderId::from("O-UNKNOWN");
            unknown.venue_order_id = VenueOrderId::from("V-UNKNOWN");
            let filled = OrderEventAny::Filled(unknown);
            (vec![filled.clone()], vec![filled])
        }
        // Only fills and voids are awaited by clients, so other declined events never NACK
        DeclineCase::UnknownOrderCancel => {
            let canceled = OrderCanceledSpec::builder()
                .instrument_id(instrument.id())
                .client_order_id(ClientOrderId::from("O-UNKNOWN"))
                .venue_order_id(VenueOrderId::from("V-UNKNOWN"))
                .account_id(fill.account_id)
                .build();
            (vec![OrderEventAny::Canceled(canceled)], Vec::new())
        }
    };

    for event in &events {
        engine.process(event);
    }

    assert_eq!(*nacks.borrow(), expected);
}

// Engine holding one accepted BUY 100 limit order O-NACK (venue V-NACK), with a recorder of
// every event republished on the fill-declined topics
fn nack_engine() -> (
    ExecutionEngine,
    InstrumentAny,
    Rc<RefCell<Vec<OrderEventAny>>>,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    cache
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .unwrap();

    let engine = ExecutionEngine::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        None,
    );

    set_message_bus(Rc::new(RefCell::new(MessageBus::default())));

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-NACK"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let account_id = AccountId::from("SIM-001");
    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    cache.borrow_mut().update_order(&submitted).unwrap();
    let accepted = TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("V-NACK"));
    cache.borrow_mut().update_order(&accepted).unwrap();

    let nacks: Rc<RefCell<Vec<OrderEventAny>>> = Rc::new(RefCell::new(Vec::new()));
    let capture = Rc::clone(&nacks);
    msgbus::subscribe_order_events(
        "events.order_fill_declined.*".into(),
        TypedHandler::from(move |event: &OrderEventAny| {
            capture.borrow_mut().push(event.clone());
        }),
        None,
    );

    (engine, instrument, nacks)
}

fn nack_order_fill(instrument: &InstrumentAny, trade_id: &str, last_qty: Quantity) -> OrderFilled {
    OrderFilledSpec::builder()
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-NACK"))
        .venue_order_id(VenueOrderId::from("V-NACK"))
        .account_id(AccountId::from("SIM-001"))
        .trade_id(TradeId::from(trade_id))
        .order_side(OrderSide::Buy)
        .order_type(OrderType::Limit)
        .last_qty(last_qty)
        .last_px(Price::from("1.00000"))
        .currency(instrument.quote_currency())
        .liquidity_side(LiquiditySide::Taker)
        .build()
}

fn nack_order_fill_void(fill: &OrderFilled, voided_qty: Quantity) -> OrderFillVoided {
    OrderFillVoidedSpec::builder()
        .trader_id(fill.trader_id)
        .strategy_id(fill.strategy_id)
        .instrument_id(fill.instrument_id)
        .client_order_id(fill.client_order_id)
        .venue_order_id(fill.venue_order_id)
        .account_id(fill.account_id)
        .trade_id(fill.trade_id)
        .voided_qty(voided_qty)
        .order_side(fill.order_side)
        .order_type(fill.order_type)
        .last_px(fill.last_px)
        .currency(fill.currency)
        .liquidity_side(fill.liquidity_side)
        .build()
}
